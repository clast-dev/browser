//! Owner-readable audit records. Only the allowlisted event reaches the writer.

use clast_browser_os::files::{self, Private as _};
use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use clast_browser_engine::{Chord, Described, HeldKey, SignInState};
use clast_browser_protocol::settings::{Key, Parsed, Setting};
use clast_browser_protocol::{
    Condition, ErrorBody, ErrorCode, Event, JournalAgent, JournalCondition, JournalCursor,
    JournalDay, JournalEvent, JournalOutcome, JournalStep, JournalTarget, Op, ReceiptState, Reply,
    SECRET_MARK, SecretValue, SetupItem, Step, Target, Text,
};
use tokio::sync::{mpsc, oneshot};

use crate::{lock, receipts, scope, secrets};

const SWEEP_INTERVAL: Duration = Duration::from_secs(3600);
const PAGE_BYTES: u64 = 512 << 10;
const FIELD_BYTES: usize = 4096;
const ENQUEUE_TIMEOUT: Duration = Duration::from_secs(1);
static DROPPED_EVENTS: AtomicU64 = AtomicU64::new(0);

struct Settings {
    record: bool,
    retention: Duration,
    max_size: u64,
    full_urls: bool,
}

impl Settings {
    fn new(settings: &[Setting]) -> Self {
        let parsed = |key: Key| {
            let value = settings.iter().find(|s| s.key == key.name());
            value
                .and_then(|v| key.parse(&v.value).ok())
                .unwrap_or_else(|| key.parse(key.default_text()).expect("valid default"))
        };
        let Parsed::Time(Some(retention)) = parsed(Key::JournalRetention) else {
            unreachable!()
        };
        let Parsed::Bytes(max_size) = parsed(Key::JournalMaxSize) else {
            unreachable!()
        };
        Self {
            record: parsed(Key::JournalRecord) == Parsed::Switch(true),
            retention,
            max_size,
            full_urls: parsed(Key::JournalFullUrls) == Parsed::Switch(true),
        }
    }
}

pub(crate) struct Journal {
    dir: PathBuf,
    settings: Arc<Settings>,
    writer: OnceLock<mpsc::Sender<Command>>,
}

enum Command {
    Append(Box<JournalEvent>),
    Flush(oneshot::Sender<()>),
}

pub(crate) enum Query {
    List,
    Show(String, Option<JournalCursor>),
}

impl Journal {
    pub(crate) fn new(state: &Path, settings: &[Setting]) -> Self {
        Self {
            dir: state.join("journal"),
            settings: Arc::new(Settings::new(settings)),
            writer: OnceLock::new(),
        }
    }

    /// Workspace ids are sequential and restart from w1 in an empty journal.
    /// Skip ids still in use by the retained audit records.
    pub(crate) fn next_workspace(&self) -> u64 {
        days(&self.dir)
            .unwrap_or_default()
            .iter()
            .filter_map(|file| workspace_number(&file.session))
            .max()
            .unwrap_or(0)
            + 1
    }

    pub(crate) fn start(&self) {
        self.writer.get_or_init(|| {
            let (tx, mut rx) = mpsc::channel(64);
            let mut store = Store {
                dir: self.dir.clone(),
                settings: self.settings.clone(),
                size: 0,
                warned: false,
            };
            tokio::spawn(async move {
                // Sweep before the first append so its size includes files
                // retained across a restart.
                let Ok(swept) = tokio::task::spawn_blocking(move || {
                    store.handle(None);
                    store
                })
                .await
                else {
                    return;
                };
                store = swept;
                let mut sweep = tokio::time::interval_at(
                    tokio::time::Instant::now() + SWEEP_INTERVAL,
                    SWEEP_INTERVAL,
                );
                sweep.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    let command = tokio::select! {
                        biased;
                        _ = sweep.tick() => None,
                        command = rx.recv() => match command {
                            Some(command) => Some(command),
                            None => break,
                        },
                    };
                    let Ok(updated) = tokio::task::spawn_blocking(move || {
                        store.handle(command);
                        store
                    })
                    .await
                    else {
                        break;
                    };
                    store = updated;
                }
            });
            tx
        });
    }

    pub(crate) fn recording(&self) -> bool {
        self.settings.record
    }

    pub(crate) async fn append(&self, event: JournalEvent) {
        if let Some(writer) = self.writer.get()
            && let Err(mpsc::error::SendTimeoutError::Timeout(_)) = writer
                .send_timeout(Command::Append(Box::new(event)), ENQUEUE_TIMEOUT)
                .await
            && DROPPED_EVENTS.fetch_add(1, Ordering::Relaxed) == 0
        {
            eprintln!("clast-browserd: agent journal queue is full; dropping events");
        }
    }

    pub(crate) async fn flush(&self) {
        if let Some(writer) = self.writer.get() {
            let (tx, rx) = oneshot::channel();
            if writer.send(Command::Flush(tx)).await.is_ok() {
                let _ = rx.await;
            }
        }
    }

    /// Lets the writer save what it has queued, so an action that just
    /// finished is in a read. A read never waits on a writer that cannot
    /// take the request, or that is slow: it then shows what is saved.
    async fn settle(&self) {
        if let Some(writer) = self.writer.get() {
            let (tx, rx) = oneshot::channel();
            if writer.try_send(Command::Flush(tx)).is_ok() {
                let _ = tokio::time::timeout(ENQUEUE_TIMEOUT, rx).await;
            }
        }
    }

    pub(crate) async fn read(&self, query: Query) -> Result<Reply, ErrorBody> {
        if let Query::Show(session, cursor) = &query
            && (workspace_number(session).is_none()
                || cursor.as_ref().is_some_and(|c| !valid_day(&c.day)))
        {
            return Err(crate::err(
                ErrorCode::BadRequest,
                "invalid journal session or cursor",
            ));
        }
        self.settle().await;
        let unavailable = || crate::err(ErrorCode::Engine, "journal is unavailable");
        let dir = self.dir.clone();
        let retention = self.settings.retention;
        tokio::task::spawn_blocking(move || read(&dir, retention, query))
            .await
            .map_err(|_| unavailable())?
            .map_err(|_| unavailable())
    }
}

impl Journal {
    /// Every retained event of `session`, oldest first.
    pub(crate) async fn events(&self, session: &str) -> Result<Vec<JournalEvent>, ErrorBody> {
        let mut all = Vec::new();
        let mut cursor = None;
        loop {
            let Reply::JournalShow { events, next } =
                self.read(Query::Show(session.to_owned(), cursor)).await?
            else {
                unreachable!("a show answers a page of events")
            };
            all.extend(events);
            match next {
                Some(next) => cursor = Some(next),
                None => return Ok(all),
            }
        }
    }
}

#[derive(Default)]
pub(crate) struct Session {
    values: Mutex<Values>,
    snapshots: Mutex<HashMap<String, Snapshot>>,
}

/// Most input values a session remembers, and their total bytes. Past
/// either, [`Values::overflowed`] is set for the session's lifetime.
const MAX_VALUES: usize = 1024;
const MAX_VALUE_BYTES: usize = 1 << 20;
const MAX_SECRETS: usize = 256;
const MAX_SECRET_BYTES: usize = 256 << 10;

/// The shortest start of a value that counts where a locator name ends:
/// snapshots cut long names (WebKit at 256 UTF-16 units), like
/// `secrets::MIN_CUT`.
const MIN_CUT: usize = 4;

/// The values this session typed, filled or pasted, in memory only.
#[derive(Default)]
struct Values {
    indices: HashMap<String, usize>,
    next: usize,
    bytes: usize,
    workflow_values: HashSet<String>,
    workflow_bytes: usize,
    workflow_redactor: Option<Arc<secrets::Redactor>>,
    /// What test setup gave the session's pages, which may show it, with how
    /// many items hold each: one that is refused takes back only its own.
    setup_values: HashMap<String, usize>,
    setup_bytes: usize,
    setup_redactor: Option<Arc<secrets::Redactor>>,
    /// How many items had one that was not kept: as [`Values::overflowed`],
    /// for as long as the session lives.
    setup_lost: usize,
    /// An input or secret was not kept, so fields that could show it are dropped.
    overflowed: bool,
}

/// What one [`Values::remember_setup`] added.
#[derive(Default)]
pub(crate) struct Kept {
    values: Vec<String>,
    lost: bool,
}

impl Values {
    fn remember_secrets<'a>(&mut self, secrets: impl Iterator<Item = &'a SecretValue>) {
        if self.overflowed {
            return;
        }
        let before = self.workflow_values.len();
        for SecretValue(value) in secrets {
            if value.is_empty() || self.workflow_values.contains(value) {
                continue;
            }
            if self.workflow_values.len() == MAX_SECRETS
                || self.workflow_bytes + value.len() > MAX_SECRET_BYTES
            {
                self.overflowed = true;
                break;
            }
            self.workflow_bytes += value.len();
            self.workflow_values.insert(value.clone());
        }
        if self.workflow_values.len() != before {
            self.workflow_redactor =
                secrets::Redactor::from_values(self.workflow_values.iter().map(String::as_str));
        }
    }

    fn remember_setup(&mut self, item: &SetupItem) -> Kept {
        match item {
            SetupItem::Cookie(cookie) => self.remember_given([&cookie.value]),
            SetupItem::LocalStorage(s) | SetupItem::SessionStorage(s) => {
                self.remember_given(s.items.values())
            }
            SetupItem::Script(_) => Kept::default(),
        }
    }

    /// Values a test gave its workspace.
    fn remember_given<'a>(&mut self, values: impl IntoIterator<Item = &'a String>) -> Kept {
        let mut kept = Kept::default();
        for value in values.into_iter().filter(|v| !v.is_empty()) {
            if let Some(items) = self.setup_values.get_mut(value) {
                *items += 1;
            } else if self.setup_values.len() < MAX_SECRETS
                && self.setup_bytes + value.len() <= MAX_SECRET_BYTES
            {
                self.setup_bytes += value.len();
                self.setup_values.insert(value.clone(), 1);
            } else {
                self.setup_lost += 1;
                kept.lost = true;
                break;
            }
            kept.values.push(value.clone());
        }
        self.setup_redactor = secrets::Redactor::setup(self.setup_values.keys());
        kept
    }

    fn forget_setup(&mut self, kept: Kept) {
        for value in kept.values {
            if let Some(items) = self.setup_values.get_mut(&value) {
                *items -= 1;
                if *items == 0 {
                    self.setup_values.remove(&value);
                    self.setup_bytes -= value.len();
                }
            }
        }
        self.setup_lost -= usize::from(kept.lost);
        self.setup_redactor = secrets::Redactor::setup(self.setup_values.keys());
    }

    fn variable(&mut self, text: &str) -> String {
        if let Some(index) = self.indices.get(text) {
            return variable(*index);
        }
        self.next += 1;
        if self.indices.len() < MAX_VALUES && self.bytes + text.len() <= MAX_VALUE_BYTES {
            self.bytes += text.len();
            self.indices.insert(text.to_owned(), self.next);
        } else {
            self.overflowed = true;
        }
        variable(self.next)
    }

    fn typed(&self, text: &str) -> bool {
        self.indices.contains_key(text)
    }

    fn lost(&self) -> bool {
        self.overflowed || self.setup_lost > 0
    }

    fn locator_contains_value(&self, text: &str) -> bool {
        self.lost()
            || self.indices.keys().any(|value| {
                let normalized = secrets::norm(value);
                [value.as_str(), normalized.as_str()]
                    .into_iter()
                    .filter(|v| !v.is_empty())
                    .any(|v| value_matches(text, v).next().is_some() || ends_with_start_of(text, v))
            })
    }

    /// Whether an origin holds a typed value, however it was typed.
    fn origin_contains_value(&self, origin: &str) -> bool {
        self.lost()
            || self.indices.keys().any(|value| {
                secrets::host_forms(&secrets::norm(value))
                    .filter(|value| !value.is_empty())
                    .any(|value| value_matches(origin, &value).next().is_some())
            })
    }

    fn replace(&self, text: &mut String) {
        // Match the original text so a placeholder cannot hide another value
        // or become input to another replacement.
        let mut spans = Vec::new();
        for (value, index) in &self.indices {
            if value.is_empty() {
                continue;
            }
            for start in value_matches(text, value) {
                spans.push((start, start + value.len(), *index));
            }
        }
        if text.contains(['%', '+']) {
            // If encoding hid a match, redact the field as a unit. Mapping
            // each match to the raw text distinguishes a hidden match from
            // a plain one elsewhere in the same field.
            let encoded = self.encoded_value(text, text);
            let form = if text.contains('+') {
                self.encoded_value(text, &text.replace('+', " "))
            } else {
                None
            };
            if let Some(index) = encoded.into_iter().chain(form).min() {
                *text = variable(index);
                return;
            }
        }
        if spans.is_empty() {
            return;
        }
        spans.sort_unstable_by_key(|&(start, end, index)| (start, std::cmp::Reverse(end), index));
        let mut out = String::new();
        let mut pos = 0;
        let mut spans = spans.into_iter().peekable();
        while let Some((start, mut end, index)) = spans.next() {
            while let Some(&(next, next_end, _)) = spans.peek()
                && next < end
            {
                end = end.max(next_end);
                spans.next();
            }
            out.push_str(&text[pos..start]);
            out.push_str(&variable(index));
            pos = end;
        }
        out.push_str(&text[pos..]);
        *text = out;
    }

    fn encoded_value(&self, raw: &str, source: &str) -> Option<usize> {
        let (offsets, bytes): (Vec<_>, Vec<_>) = secrets::percent_bytes(source).unzip();
        let decoded = String::from_utf8_lossy(&bytes);
        if decoded == raw {
            return None;
        }
        self.indices
            .iter()
            .filter(|(value, _)| !value.is_empty())
            .filter_map(|(value, &index)| {
                let short = is_short(value);
                value_matches(&decoded, value)
                    .any(|at| {
                        if matches!(decoded, std::borrow::Cow::Owned(_)) {
                            return true; // Invalid UTF-8 changed the offsets.
                        }
                        let start = offsets[at];
                        let end = offsets.get(at + value.len()).copied().unwrap_or(raw.len());
                        raw.get(start..end) != Some(value.as_str())
                            || (short && !value_boundaries(raw, start, end))
                    })
                    .then_some(index)
            })
            .min()
    }
}

fn is_short(value: &str) -> bool {
    value.chars().nth(MIN_CUT - 1).is_none()
}

fn value_boundaries(text: &str, start: usize, end: usize) -> bool {
    text[..start]
        .chars()
        .next_back()
        .is_none_or(|c| !c.is_alphanumeric())
        && text[end..]
            .chars()
            .next()
            .is_none_or(|c| !c.is_alphanumeric())
}

fn value_matches<'a>(text: &'a str, value: &'a str) -> impl Iterator<Item = usize> + 'a {
    let short = is_short(value);
    secrets::occurrences(text, value)
        .filter(move |&at| !short || value_boundaries(text, at, at + value.len()))
}

/// Whether `text` ends with a start of `value` of [`MIN_CUT`] characters or
/// more, before an optional ` …`: where a snapshot cut the value off.
fn ends_with_start_of(text: &str, value: &str) -> bool {
    let text = text.trim_end_matches('…').trim_end();
    let Some((head, _)) = value.char_indices().nth(MIN_CUT) else {
        return false;
    };
    text.match_indices(&value[..head]).any(|(at, _)| {
        let tail = &text[at..];
        value.starts_with(tail)
    })
}

/// Whether `describe.js` can have cut this label, text or test id: at 64 UTF-16
/// units, or one less before a surrogate pair.
fn was_cut(described: &str) -> bool {
    described.encode_utf16().count() >= 63
}

fn variable(index: usize) -> String {
    format!("{{value_{index}}}")
}

/// The passwords the engine hid in one read of a page
/// ([`clast_browser_engine::Context::snapshot_and_hidden`]); `None` for more
/// than is kept, which hides an event with a text of that read whole.
pub(crate) type HiddenIn = Option<Arc<[String]>>;

/// What is kept of them for one read: room for the 256 values a tab keeps, but
/// not for the megabytes a page can fill in.
const HIDDEN_BYTES: usize = 64 << 10;

/// The same for all reads of parts of one page, whose targets stay together.
const PAGE_HIDDEN_BYTES: usize = 1 << 20;

struct Snapshot {
    revision: u64,
    url: String,
    refs: HashMap<String, (JournalTarget, HiddenIn)>,
    /// Of the last read, which the next one mostly shares.
    hidden: HiddenIn,
    /// The bytes of all that `refs` has of those.
    hidden_bytes: usize,
}

impl Session {
    pub(crate) fn remember_secrets<'a>(&self, secrets: impl Iterator<Item = &'a SecretValue>) {
        lock(&self.values).remember_secrets(secrets);
    }

    /// Hides the values of `item` in what is recorded from now on.
    pub(crate) fn remember_setup(&self, item: &SetupItem) -> Kept {
        lock(&self.values).remember_setup(item)
    }

    /// The same for a saved or restored test sign-in, for good.
    pub(crate) fn remember_sign_in(&self, state: &SignInState) {
        let stored = state.local_storage.iter().flat_map(|(_, items)| items);
        let stored = stored.map(|(_, value)| value);
        let cookies = state.cookies.iter().map(|c| &c.value);
        lock(&self.values).remember_given(cookies.chain(stored));
    }

    /// Takes back one of those: the item was refused.
    pub(crate) fn forget_setup(&self, kept: Kept) {
        lock(&self.values).forget_setup(kept);
    }

    /// `event` as the browsing history may keep it: without values of test
    /// setup, or not at all when some are not known any more.
    pub(crate) fn for_history<'a>(&self, event: &'a Event) -> Option<Cow<'a, Event>> {
        let values = lock(&self.values);
        if values.setup_lost > 0 {
            return None;
        }
        let Some(redactor) = &values.setup_redactor else {
            return Some(Cow::Borrowed(event));
        };
        let mut event = event.clone();
        redactor.event(&mut event);
        Some(Cow::Owned(event))
    }

    /// Keeps the targets of `snap`, in which the engine hid `hidden`. Answers
    /// what it keeps of those.
    pub(crate) fn snapshot(
        &self,
        tab: &str,
        snap: &clast_browser_engine::PageSnapshot,
        hidden: &[String],
        scoped: bool,
    ) -> HiddenIn {
        // Of what the engine hid only its app knows: a name or an address with a
        // mark can have the rest of a secret.
        let marked = |name: &String| snap.held.is_some() && name.contains(SECRET_MARK);
        let url = match &snap.held {
            Some(held) => scope::hide_marked_address(&held.url),
            None => snap.url.clone(),
        };
        let found: Vec<_> = scope::refs(&snap.text)
            .map(|found| {
                let target = JournalTarget {
                    role: Some(found.role.to_owned()),
                    name: found.name.map(|name| match marked(&name) {
                        true => SECRET_MARK.to_owned(),
                        false => name,
                    }),
                    frame: found.frame.map(str::to_owned),
                    ..JournalTarget::default()
                };
                (found.reference.to_owned(), target)
            })
            .collect();
        let bytes = |p: &String| p.len() + size_of::<String>();
        let bytes: usize = hidden.iter().map(bytes).sum();
        let mut snapshots = lock(&self.snapshots);
        let (last, kept) = match snapshots.get(tab) {
            Some(s) if scoped && s.revision == snap.revision => (s.hidden.clone(), s.hidden_bytes),
            Some(s) => (s.hidden.clone(), 0),
            None => (None, 0),
        };
        let (hidden, hidden_bytes) = match last {
            Some(last) if *last == *hidden => (Some(last), kept.max(bytes)),
            _ if bytes <= HIDDEN_BYTES && kept + bytes <= PAGE_HIDDEN_BYTES => {
                (Some(hidden.into()), kept + bytes)
            }
            _ => (None, kept),
        };
        let found = found.into_iter();
        let refs = found
            .map(|(r, target)| (r, (target, hidden.clone())))
            .collect();
        if let Some(last) = snapshots.get_mut(tab) {
            if last.revision > snap.revision {
                return hidden;
            }
            if scoped && last.revision == snap.revision {
                last.refs.extend(refs);
                last.url = url;
                last.hidden.clone_from(&hidden);
                last.hidden_bytes = hidden_bytes;
                return hidden;
            }
        }
        snapshots.insert(
            tab.to_owned(),
            Snapshot {
                revision: snap.revision,
                url,
                refs,
                hidden: hidden.clone(),
                hidden_bytes,
            },
        );
        hidden
    }

    pub(crate) fn close(&self, tab: &str) {
        lock(&self.snapshots).remove(tab);
    }

    pub(crate) fn clear(&self) {
        lock(&self.snapshots).clear();
    }
}

pub(crate) struct Pending {
    event: JournalEvent,
    started: Instant,
    secrets: Option<Arc<secrets::Redactor>>,
    retained: Option<Arc<secrets::Redactor>>,
    /// What the tab's password fields held.
    passwords: Vec<String>,
    /// The passwords the engine hid when the event's targets and the texts it
    /// checked were read. One typed later leaves other parts of a secret.
    reads: BTreeSet<HiddenIn>,
}

impl Pending {
    pub(crate) fn new(
        journal: &Journal,
        session: &Session,
        id: &str,
        tab: Option<&str>,
        op: &Op,
        action: Option<String>,
        retained: Option<Arc<secrets::Redactor>>,
    ) -> Option<Self> {
        let mut values = lock(&session.values);
        let secret = crate::workflow_secrets(op).and_then(|secrets| {
            values.remember_secrets(secrets.values());
            secrets::Redactor::new(secrets)
        });
        let snapshots = lock(&session.snapshots);
        let snapshot = tab.and_then(|t| snapshots.get(t));
        let reads = RefCell::new(BTreeSet::new());
        let reference = |r: &str| {
            let (target, hidden) = snapshot.and_then(|s| s.refs.get(r)).cloned()?;
            reads.borrow_mut().insert(hidden);
            Some(JournalTarget {
                r#ref: Some(r.to_owned()),
                ..target
            })
        };
        let mut event = JournalEvent {
            id: crate::random_hex()[..32].to_owned(),
            at: 0,
            session: id.to_owned(),
            tab: tab.map(str::to_owned),
            revision: None,
            op: String::new(),
            action,
            target: None,
            url: None,
            value: None,
            key: None,
            option: None,
            gesture: None,
            origin: None,
            unit: None,
            file_count: None,
            accept: None,
            steps: None,
            viewport: None,
            name: None,
            agent: None,
            outcome: JournalOutcome::Done,
            duration_ms: 0,
        };
        let name = match op {
            Op::OpenTab { url } => {
                event.url = url
                    .as_deref()
                    .and_then(|u| journal_url(u, journal.settings.full_urls));
                "open_tab"
            }
            Op::Navigate { url, .. } => {
                event.url = journal_url(url, journal.settings.full_urls);
                "navigate"
            }
            // These inputs can contain typed text, clipboard contents or
            // a dialog response. Record only the operation.
            Op::Drive { .. } => "drive",
            Op::DriveEnd { .. } => "drive_end",
            Op::WatchedDialog { .. } => "watched_dialog",
            Op::SetViewport { viewport, .. } => {
                event.viewport = Some(clast_browser_protocol::viewport_text(*viewport));
                "set_viewport"
            }
            Op::EmulateMedia { .. } => "emulate_media",
            Op::AddCertificateHost { .. } => "add_certificate_host",
            Op::RemoveCertificateHosts { .. } => "remove_certificate_hosts",
            Op::RunPageScript { .. } => "run_page_script",
            Op::EmulateDevice { .. } => "emulate_device",
            Op::EmulateNetwork { .. } => "emulate_network",
            // Its values and source can be credentials.
            Op::AddTestSetup { .. } => "add_test_setup",
            Op::RemoveTestSetup { .. } => "remove_test_setup",
            Op::Workflow { steps, .. } => {
                event.steps = Some(
                    steps
                        .iter()
                        .map(|s| step(&s.step, &reference, &mut values, journal.settings.full_urls))
                        .collect(),
                );
                "workflow"
            }
            Op::RunSaved { name, vars, .. } => {
                // What the replay types is remembered as a workflow's
                // inputs are, so later events cannot show it.
                for value in vars.values() {
                    values.variable(value);
                }
                event.name = Some(name.clone()).filter(|n| crate::saved::valid_name(n));
                "run_saved"
            }
            Op::Click { r#ref, .. } => {
                event.target = reference(r#ref);
                "click"
            }
            Op::Type { r#ref, text, .. } | Op::Fill { r#ref, text, .. } => {
                event.target = reference(r#ref);
                event.value = Some(values.variable(text));
                if matches!(op, Op::Fill { .. }) {
                    "fill"
                } else {
                    "type"
                }
            }
            // The password is never the service's to record: the event
            // names the field and nothing more.
            Op::FillLogin { r#ref, .. } => {
                event.target = reference(r#ref);
                "fill_login"
            }
            Op::Press { r#ref, key, .. } => {
                event.target = r#ref.as_deref().and_then(reference);
                event.key = chord_key(key);
                "press"
            }
            Op::Paste { r#ref, text, .. } => {
                event.target = r#ref.as_deref().and_then(reference);
                event.value = Some(values.variable(text));
                "paste"
            }
            Op::SelectOption { r#ref, option, .. } => {
                event.target = reference(r#ref);
                event.option = Some(values.variable(option));
                "select_option"
            }
            Op::Upload { r#ref, uploads, .. } => {
                event.target = reference(r#ref);
                event.file_count = Some(uploads.len());
                "upload"
            }
            Op::Pointer {
                r#ref,
                gesture,
                origin,
                unit,
                ..
            } => {
                event.target = reference(r#ref);
                event.gesture = Some(gesture.clone());
                event.origin = Some(*origin);
                event.unit = Some(*unit);
                "pointer"
            }
            Op::AnswerDialog { accept, text, .. } => {
                event.accept = Some(*accept);
                event.value = text.as_deref().map(|text| values.variable(text));
                "answer_dialog"
            }
            Op::Back { .. } => "back",
            Op::Forward { .. } => "forward",
            Op::Reload { .. } => "reload",
            Op::Stop { .. } => "stop",
            Op::CloseTab { .. } => "close_tab",
            Op::KeyDown { key, .. } => {
                event.key = held_key(key);
                "key_down"
            }
            Op::KeyUp { key, .. } => {
                event.key = held_key(key);
                "key_up"
            }
            Op::PickStart { .. } => "pick_start",
            Op::PickCancel { .. } => "pick_cancel",
            // Its headers and body can be credentials.
            Op::AddRequestRule { .. } => "add_request_rule",
            Op::RemoveRequestRules { .. } => "remove_request_rules",
            _ => return None,
        };
        if let Some(snapshot) = snapshot.filter(|_| event.target.is_some()) {
            event.revision = Some(snapshot.revision);
            event.url = journal_url(&snapshot.url, journal.settings.full_urls);
        }
        event.op = name.to_owned();
        Some(Self {
            event,
            started: Instant::now(),
            secrets: secret,
            retained,
            passwords: Vec::new(),
            reads: reads.into_inner(),
        })
    }

    /// Names the joined agent that acts. Taken before the call runs: its
    /// grant may end meanwhile.
    pub(crate) fn by(mut self, agent: Option<JournalAgent>) -> Self {
        self.event.agent = agent;
        self
    }

    /// Adds what the engine read from the change's target to the event's
    /// target; the scrub in [`Pending::finish`] still applies to it.
    pub(crate) fn describe(&mut self, described: Described) {
        let Described {
            label,
            text,
            test_id,
        } = described;
        if label.is_none() && text.is_none() && test_id.is_none() {
            return;
        }
        let target = self.event.target.get_or_insert_default();
        target.label = label;
        target.text = text;
        target.test_id = test_id;
    }

    /// Says that the change's target is in a frame document of `origin`. What
    /// a snapshot showed stays: it can hide a password only the page knows.
    pub(crate) fn in_frame(&mut self, origin: String) {
        let target = self.event.target.get_or_insert_default();
        target.frame.get_or_insert(origin);
    }

    /// Hides what the tab's password fields held, `passwords`, also when no
    /// call typed it. `reads` are the ones the engine hid in the snapshots a
    /// workflow checked.
    pub(crate) fn hide(&mut self, passwords: Vec<String>, mut reads: BTreeSet<HiddenIn>) {
        self.passwords = passwords;
        self.reads.append(&mut reads);
    }

    /// Hides the text of each check for one of `revealed`. Not every engine
    /// says what the password fields held, and a part of a password is none.
    pub(crate) fn hide_checks(&mut self, revealed: &[String]) {
        let steps = self.event.steps.iter_mut().flatten();
        for until in steps.filter_map(|step| step.until.as_mut()) {
            if until.kind == "text" && until.text.as_ref().is_some_and(|t| revealed.contains(t)) {
                until.text = Some(SECRET_MARK.to_owned());
            }
        }
    }

    pub(crate) fn finish(
        self,
        session: &Session,
        result: &Result<Reply, ErrorBody>,
        retained: Option<Arc<secrets::Redactor>>,
    ) -> Option<JournalEvent> {
        if receipts::outcome(result).0 != ReceiptState::Done {
            return None;
        }
        let mut event = self.event;
        match result.as_ref().ok()? {
            Reply::Tab { tab } if event.op == "open_tab" => event.tab = Some(tab.clone()),
            Reply::Workflow(report) => {
                if event.op == "run_saved" {
                    event.tab.clone_from(&report.tab);
                }
                let skipped: HashSet<_> = report.skipped.iter().map(|s| s.step).collect();
                let steps = event.steps.take().unwrap_or_default();
                event.steps = Some(
                    steps
                        .into_iter()
                        .zip(1..)
                        .filter_map(|(step, i)| (!skipped.contains(&i)).then_some(step))
                        .collect(),
                );
            }
            _ => {}
        }
        event.at = UNIX_EPOCH.elapsed().unwrap_or_default().as_millis() as u64;
        event.duration_ms = self.started.elapsed().as_millis() as u64;
        let values = lock(&session.values);
        // One this session typed is its variable, which a replay can fill in.
        let untyped = self.passwords.iter().filter(|p| !values.typed(p));
        let redactor = secrets::Redactor::combined(
            self.secrets
                .iter()
                .chain(&self.retained)
                .chain(&retained)
                .chain(&values.workflow_redactor)
                .chain(&secrets::Redactor::held(untyped))
                .chain(&values.setup_redactor)
                .map(|r| &**r),
        )
        .and_then(
            |all| match self.reads.iter().map(Option::as_deref).collect() {
                Some::<Vec<_>>(reads) => all.over(reads),
                None => Some(secrets::Redactor::everything()),
            },
        );
        scrub(&mut event, &values, redactor.as_deref(), &self.passwords);
        Some(event)
    }
}

/// The tab and ref of a change that acts on one element, the target its
/// event names.
pub(crate) fn target_ref(op: &Op) -> Option<(&str, &str)> {
    match op {
        Op::Click { tab, r#ref }
        | Op::Type { tab, r#ref, .. }
        | Op::Fill { tab, r#ref, .. }
        | Op::FillLogin { tab, r#ref }
        | Op::SelectOption { tab, r#ref, .. }
        | Op::Upload { tab, r#ref, .. }
        | Op::Pointer { tab, r#ref, .. }
        | Op::Press {
            tab,
            r#ref: Some(r#ref),
            ..
        }
        | Op::Paste {
            tab,
            r#ref: Some(r#ref),
            ..
        } => Some((tab, r#ref)),
        _ => None,
    }
}

fn journal_url(raw: &str, full: bool) -> Option<String> {
    let mut url = url::Url::parse(raw).ok()?;
    let origin = url.origin();
    if !matches!(origin, url::Origin::Tuple(..)) {
        return None;
    }
    if !full {
        return Some(origin.ascii_serialization());
    }
    // Credentials in a URL are never journaled, even with full URLs enabled.
    if url.has_authority() {
        let _ = url.set_username("");
        let _ = url.set_password(None);
    }
    Some(url.into())
}

fn step(
    step: &Step,
    reference: &impl Fn(&str) -> Option<JournalTarget>,
    values: &mut Values,
    full_urls: bool,
) -> JournalStep {
    let (name, target, text) = match step {
        Step::Navigate { .. } => ("navigate", None, None),
        Step::SetViewport { .. } => ("set_viewport", None, None),
        Step::Click { target } => ("click", Some(target), None),
        Step::Type { target, text } => ("type", Some(target), Some(text)),
        Step::Press { target, .. } => ("press", target.as_ref(), None),
        Step::Fill { target, text } => ("fill", Some(target), Some(text)),
        Step::Pointer { target, .. } => ("pointer", Some(target), None),
        Step::SelectOption { target, .. } => ("select_option", Some(target), None),
        Step::Paste { target, text } => ("paste", target.as_ref(), Some(text)),
        Step::Sleep { .. } => ("sleep", None, None),
        Step::Extract { target } => ("extract", Some(target), None),
        Step::Wait { until, .. } => ("wait", condition_target(until), None),
        Step::Assert { that } => ("assert", condition_target(that), None),
    };
    let target = match target {
        Some(Target::Selector(css)) => Some(JournalTarget {
            css: Some(css.clone()),
            ..JournalTarget::default()
        }),
        Some(Target::Ref(r)) => reference(r),
        None => None,
    };
    let value = text.map(|text| match text {
        Text::Plain(text) => values.variable(text),
        Text::Secret(_) => SECRET_MARK.to_owned(),
    });
    let mut out = JournalStep {
        step: name.to_owned(),
        target,
        url: None,
        value,
        key: None,
        option: None,
        gesture: None,
        origin: None,
        unit: None,
        ms: None,
        timeout_ms: None,
        until: None,
        viewport: None,
    };
    match step {
        Step::Navigate { url } => out.url = journal_url(url, full_urls),
        Step::Press { key, .. } => out.key = chord_key(key),
        Step::SelectOption { option, .. } => out.option = Some(values.variable(option)),
        Step::Pointer {
            gesture,
            origin,
            unit,
            ..
        } => {
            out.gesture = Some(gesture.clone());
            out.origin = Some(*origin);
            out.unit = Some(*unit);
        }
        Step::Sleep { ms } => out.ms = Some(*ms),
        Step::SetViewport { size, .. } => {
            out.viewport = Some(clast_browser_protocol::viewport_text(*size));
        }
        Step::Wait { until, timeout_ms } => {
            out.until = Some(journal_condition(until));
            out.timeout_ms = *timeout_ms;
        }
        Step::Assert { that } => out.until = Some(journal_condition(that)),
        _ => {}
    }
    out
}

/// A condition's kind and, for `text` and `url`, its text; [`scrub`]
/// replaces typed values and secrets in that text.
fn journal_condition(condition: &Condition) -> JournalCondition {
    let (kind, text) = match condition {
        Condition::Text(text) => ("text", Some(text.clone())),
        Condition::Url(text) => ("url", Some(text.clone())),
        Condition::Visible(_) => ("visible", None),
        Condition::Gone(_) => ("gone", None),
    };
    JournalCondition {
        kind: kind.to_owned(),
        text,
    }
}

/// Whether a key's name is one a person can read back as a keystroke
/// rather than as text: not a letter, digit or space, which type one.
fn is_named(key: &clast_browser_engine::Key) -> bool {
    !(key.code.starts_with("Key") || key.code.starts_with("Digit") || key.code == "Space")
}

/// A press's key as written, only when it is a named key or a chord with
/// Control, Alt or Meta (or `Mod`), so recorded keys cannot spell a typed
/// value.
fn chord_key(key: &str) -> Option<String> {
    let chord: Chord = key.parse().ok()?;
    let command = chord.modifiers(false)
        & (clast_browser_engine::ALT | clast_browser_engine::CONTROL | clast_browser_engine::META)
        != 0;
    (command || is_named(&chord.key)).then(|| key.to_owned())
}

/// A `key_down` or `key_up` key as written, when it is a named key or a
/// modifier.
fn held_key(key: &str) -> Option<String> {
    let held = HeldKey::parse(key, 0).ok()?;
    (held.modifier != 0 || is_named(&held.key)).then(|| key.to_owned())
}

fn condition_target(condition: &Condition) -> Option<&Target> {
    match condition {
        Condition::Visible(target) | Condition::Gone(target) => Some(target),
        _ => None,
    }
}

/// The final scrub covers every string from the client or page. Scrubbing
/// strings before JSON encoding keeps escapes and schema fields intact,
/// even when a secret is a quote or happens to equal a key. `passwords` are
/// what the tab's password fields held; `secrets` has those no call typed.
fn scrub(
    event: &mut JournalEvent,
    values: &Values,
    secrets: Option<&secrets::Redactor>,
    passwords: &[String],
) {
    // One typed as an address has it, in lowercase and without spaces around
    // it, has a variable that is found there, but not where a host encodes it.
    let untyped = passwords.iter().flat_map(|p| {
        let spaced = secrets::norm(p) != *p;
        secrets::host_forms(p).filter(move |form| spaced || !values.typed(form))
    });
    let untyped: Vec<_> = untyped.collect();
    let untyped = secrets::Redactor::held(untyped.iter()).and_then(|r| r.for_host());
    let secrets_there = secrets.and_then(|s| s.for_address());
    let hidden = secrets::Redactor::combined(secrets_there.iter().chain(&untyped).map(|r| &**r));
    // A host is lowercase, however a value was typed.
    let in_lowercase = |url: &str| {
        let mut shown = url.to_owned();
        if let Some(hidden) = &hidden {
            hidden.str(&mut shown);
        }
        shown != url
    };
    let field = |field: &mut Option<String>, replace_values: bool| {
        let Some(mut text) = field.take() else {
            return;
        };
        if text.len() > FIELD_BYTES {
            return;
        }
        if let Some(redactor) = secrets {
            let original = text.clone();
            redactor.str(&mut text);
            let has_encoded_secret = |text: &str| {
                let decoded = secrets::percent_decode(text);
                let mut redacted = decoded.clone();
                redactor.str(&mut redacted);
                redacted != decoded
            };
            let encoded_secret = original.contains(['%', '+'])
                && (has_encoded_secret(&original)
                    || has_encoded_secret(&original.replace('+', " ")));
            if text != original || encoded_secret {
                // Don't expose a fragment of a typed value that overlapped a
                // secret, or let a replacement introduce a fresh match.
                *field = Some(SECRET_MARK.to_owned());
                return;
            }
        }
        if replace_values {
            values.replace(&mut text);
            if let Some(secrets) = secrets {
                secrets.str(&mut text);
            }
        }
        if text.len() <= FIELD_BYTES {
            *field = Some(text);
        }
    };
    let input_field = |text: &mut Option<String>, locator: bool| {
        if values.lost()
            || (locator
                && text
                    .as_ref()
                    .is_some_and(|s| s.len() <= FIELD_BYTES && values.locator_contains_value(s)))
            || (locator
                && (text.as_ref()).is_some_and(|s| {
                    was_cut(s) && passwords.iter().any(|p| ends_with_start_of(s, p))
                }))
        {
            *text = None;
        } else {
            field(text, true);
        }
    };
    // CSS escapes (`\'`, `\70 `) hide a value from both matchers, and an
    // escaped match cannot be replaced in place: check the unescaped
    // selector and drop it whole.
    let css_field = |css: &mut Option<String>| {
        if let Some(raw) = css.as_deref().filter(|s| s.contains('\\')) {
            let plain = css_unescape(raw);
            let mut redacted = plain.clone();
            if let Some(redactor) = secrets {
                redactor.str(&mut redacted);
            }
            if redacted != plain {
                *css = Some(SECRET_MARK.to_owned());
                return;
            }
            values.replace(&mut redacted);
            if redacted != plain {
                *css = None;
                return;
            }
        }
        input_field(css, false);
    };
    let target = |target: &mut Option<JournalTarget>| {
        if let Some(t) = target.as_mut() {
            field(&mut t.role, false);
            input_field(&mut t.name, true);
            input_field(&mut t.label, true);
            input_field(&mut t.text, true);
            // Page-controlled and cut short, as label and text are.
            input_field(&mut t.test_id, true);
            css_field(&mut t.css);
            if let Some(origin) = &mut t.frame {
                // Hidden or not, the target stays one in a frame.
                if in_lowercase(origin) || values.origin_contains_value(origin) {
                    *origin = SECRET_MARK.to_owned();
                }
            }
            // A ref alone names no element a replay can find.
            if (JournalTarget {
                r#ref: None,
                ..t.clone()
            }) == JournalTarget::default()
            {
                *target = None;
            }
        }
    };
    let address = |url: &mut Option<String>| {
        // Before variables go in: a typed value can be a start of a password.
        if url.as_deref().is_some_and(in_lowercase) {
            *url = Some(SECRET_MARK.to_owned());
        } else {
            input_field(url, false);
        }
    };
    input_field(&mut event.action, false);
    address(&mut event.url);
    target(&mut event.target);
    field(&mut event.key, false);
    input_field(&mut event.name, false);
    // The agent chose its name, so it can hold a secret. Typed values stay:
    // they would garble a name they happen to be part of.
    if let Some(agent) = &mut event.agent {
        let mut name = Some(std::mem::take(&mut agent.name));
        field(&mut name, false);
        agent.name = name.unwrap_or_default();
    }
    for step in event.steps.iter_mut().flatten() {
        address(&mut step.url);
        target(&mut step.target);
        field(&mut step.key, false);
        if let Some(until) = &mut step.until {
            if until.kind == "url" {
                address(&mut until.text);
            } else {
                input_field(&mut until.text, false);
            }
        }
    }
}

/// `css` with its escapes resolved (CSS Syntax §4.3.7): `\` and 1 to 6 hex
/// digits, plus one optional whitespace, is that code point; `\` and any
/// other character is that character; a trailing `\` is dropped.
fn css_unescape(css: &str) -> String {
    let mut out = String::with_capacity(css.len());
    let mut chars = css.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        let mut hex = String::new();
        while hex.len() < 6
            && let Some(&h) = chars.peek()
            && h.is_ascii_hexdigit()
        {
            hex.push(h);
            chars.next();
        }
        if hex.is_empty() {
            if let Some(next) = chars.next() {
                out.push(next);
            }
            continue;
        }
        if chars.peek().is_some_and(|w| w.is_ascii_whitespace()) {
            chars.next();
        }
        let code = u32::from_str_radix(&hex, 16).unwrap_or(0xFFFD);
        out.push(
            char::from_u32(code)
                .filter(|&c| c != '\0')
                .unwrap_or('\u{FFFD}'),
        );
    }
    out
}

struct Store {
    dir: PathBuf,
    settings: Arc<Settings>,
    size: u64,
    warned: bool,
}

impl Store {
    fn handle(&mut self, command: Option<Command>) {
        let result = match command {
            Some(Command::Append(event)) => self.append(&event),
            Some(Command::Flush(done)) => {
                let _ = done.send(());
                return;
            }
            None => self.sweep(),
        };
        if let Err(error) = result
            && !self.warned
        {
            eprintln!("clast-browserd: cannot maintain the agent journal: {error}");
            self.warned = true;
        }
    }

    fn append(&mut self, event: &JournalEvent) -> io::Result<()> {
        let mut line = serde_json::to_vec(event)?;
        line.push(b'\n');
        let day = utc_day(event.at)?;
        files::create_private_dir(&self.dir)?;
        if !fs::symlink_metadata(&self.dir)?.is_dir() {
            return Err(io::Error::other("journal path is not a directory"));
        }
        let path = self.dir.join(format!("{day}-{}.jsonl", event.session));
        let mut options = OpenOptions::new();
        options.read(true).append(true).private();
        let (mut file, new) = match options.create_new(true).open_no_follow(&path) {
            Ok(file) => (file, true),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                (options.create_new(false).open_no_follow(&path)?, false)
            }
            Err(e) => return Err(e),
        };
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(io::Error::other("journal day is not a regular file"));
        }
        let len = metadata.len();
        // An interrupted write may leave a partial line. Separate it from
        // the next event so readers can skip it without losing a good entry.
        if len > 0 {
            file.seek(SeekFrom::End(-1))?;
            let mut last = [0];
            file.read_exact(&mut last)?;
            if last[0] != b'\n' {
                line.insert(0, b'\n');
            }
        }
        if let Err(e) = file.write_all(&line) {
            let _ = file.set_len(len);
            return Err(e);
        }
        self.size = self.size.saturating_add(line.len() as u64);
        if new || self.size > self.settings.max_size {
            self.sweep()?;
        }
        Ok(())
    }

    fn sweep(&mut self) -> io::Result<()> {
        let mut files = days(&self.dir)?;
        files.sort_unstable_by_key(|f| (f.modified, f.day.clone(), f.session.clone()));
        let mut size = files.iter().map(|f| f.size).sum::<u64>();
        let now = SystemTime::now();
        let newest = files.pop();
        for file in files {
            if !file.expired(now, self.settings.retention) && size <= self.settings.max_size {
                break;
            }
            fs::remove_file(file.path)?;
            size -= file.size;
        }
        if let Some(file) = newest {
            if file.expired(now, self.settings.retention) {
                fs::remove_file(&file.path)?;
                size -= file.size;
            } else if file.size > self.settings.max_size {
                size = size - file.size + file.trim(self.settings.max_size / 2)?;
            }
        }
        self.size = size;
        Ok(())
    }
}

fn read(dir: &Path, retention: Duration, query: Query) -> io::Result<Reply> {
    let mut files = days(dir)?;
    let now = SystemTime::now();
    files.retain(|file| !file.expired(now, retention));
    files.sort_unstable_by(|a, b| (&a.session, &a.day).cmp(&(&b.session, &b.day)));
    match query {
        Query::List => {
            let mut days = Vec::new();
            for file in files {
                let Some(mut reader) = file.open()? else {
                    continue;
                };
                let mut line = Vec::new();
                let mut events = 0;
                loop {
                    line.clear();
                    if reader.read_until(b'\n', &mut line)? == 0 || !line.ends_with(b"\n") {
                        break;
                    }
                    if serde_json::from_slice::<JournalEvent>(&line).is_ok() {
                        events += 1;
                    }
                }
                days.push(JournalDay {
                    session: file.session,
                    day: file.day,
                    events,
                });
            }
            Ok(Reply::JournalList { days })
        }
        Query::Show(session, cursor) => show(files, &session, cursor),
    }
}

fn show(files: Vec<DayFile>, session: &str, cursor: Option<JournalCursor>) -> io::Result<Reply> {
    let mut events = Vec::new();
    let mut bytes = 0;
    for file in files.into_iter().filter(|f| f.session == session) {
        let mut offset = match &cursor {
            Some(c) if file.day < c.day => continue,
            Some(c) if file.day == c.day => c.offset,
            _ => 0,
        };
        let Some(mut reader) = file.open()? else {
            continue;
        };
        reader.seek(SeekFrom::Start(offset))?;
        let mut line = Vec::new();
        loop {
            line.clear();
            let read = reader.read_until(b'\n', &mut line)? as u64;
            if read == 0 || !line.ends_with(b"\n") {
                break;
            }
            if let Ok(event) = serde_json::from_slice::<JournalEvent>(&line) {
                if !events.is_empty() && bytes + read > PAGE_BYTES {
                    return Ok(Reply::JournalShow {
                        events,
                        next: Some(JournalCursor {
                            day: file.day,
                            offset,
                        }),
                    });
                }
                events.push(event);
                bytes += read;
            }
            offset += read;
        }
    }
    Ok(Reply::JournalShow { events, next: None })
}

struct DayFile {
    path: PathBuf,
    session: String,
    day: String,
    size: u64,
    modified: SystemTime,
}

impl DayFile {
    fn expired(&self, now: SystemTime, retention: Duration) -> bool {
        now.duration_since(self.modified).unwrap_or_default() >= retention
    }

    fn open(&self) -> io::Result<Option<BufReader<File>>> {
        match OpenOptions::new().read(true).open_no_follow(&self.path) {
            Ok(file) => Ok(Some(BufReader::new(file))),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn trim(&self, keep: u64) -> io::Result<u64> {
        let Some(mut reader) = self.open()? else {
            return Ok(0);
        };
        // Find the last complete line, including when a previous write was
        // interrupted. Then skip any line crossing the start of the budget.
        let end = complete_end(reader.get_mut(), self.size)?;
        let start = if end <= keep {
            0
        } else {
            reader.seek(SeekFrom::Start(end - keep - 1))?;
            reader.skip_until(b'\n')?;
            reader.stream_position()?
        };
        reader.seek(SeekFrom::Start(start))?;
        let len = end - start;
        let path = self
            .path
            .with_file_name(format!(".trim-{}", crate::random_hex()));
        let mut temp = OpenOptions::new()
            .write(true)
            .create_new(true)
            .private()
            .open_no_follow(&path)?;
        let result = (|| {
            io::copy(&mut reader.take(len), &mut temp)?;
            temp.set_times(fs::FileTimes::new().set_modified(self.modified))?;
            fs::rename(&path, &self.path)
        })();
        if result.is_err() {
            let _ = fs::remove_file(&path);
        }
        result.map(|()| len)
    }
}

fn complete_end(file: &mut File, mut end: u64) -> io::Result<u64> {
    let mut buf = [0; 8192];
    while end > 0 {
        let len = end.min(buf.len() as u64) as usize;
        let start = end - len as u64;
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(&mut buf[..len])?;
        if let Some(i) = buf[..len].iter().rposition(|&byte| byte == b'\n') {
            return Ok(start + i as u64 + 1);
        }
        end = start;
    }
    Ok(0)
}

fn days(dir: &Path) -> io::Result<Vec<DayFile>> {
    match fs::symlink_metadata(dir) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Err(io::Error::other("journal path is not a directory")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    }
    let mut files = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some((day, session)) = name.to_str().and_then(|n| {
            let stem = n.strip_suffix(".jsonl")?;
            let (day, session) = stem.rsplit_once('-')?;
            (valid_day(day) && workspace_number(session).is_some()).then_some((day, session))
        }) else {
            continue;
        };
        // On Windows the entry holds the size from before a file that is
        // still open was written to.
        let meta = if cfg!(windows) {
            fs::symlink_metadata(entry.path())
        } else {
            entry.metadata()
        };
        let meta = match meta {
            Ok(meta) => meta,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if meta.is_file() {
            files.push(DayFile {
                path: entry.path(),
                session: session.to_owned(),
                day: day.to_owned(),
                size: meta.len(),
                modified: meta.modified()?,
            });
        }
    }
    Ok(files)
}

fn workspace_number(id: &str) -> Option<u64> {
    let n = id.strip_prefix('w')?;
    if n.starts_with('0') || !n.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    n.parse::<u64>().ok().filter(|&n| n < u64::MAX)
}

fn valid_day(day: &str) -> bool {
    day.len() == 10
        && day.bytes().enumerate().all(|(i, byte)| {
            if i == 4 || i == 7 {
                byte == b'-'
            } else {
                byte.is_ascii_digit()
            }
        })
}

fn utc_day(ms: u64) -> io::Result<String> {
    let seconds = (ms / 1000) as libc::time_t;
    let mut calendar = std::mem::MaybeUninit::<libc::tm>::uninit();
    // Both initialize calendar on success and use UTC regardless of TZ.
    let date = unsafe {
        #[cfg(unix)]
        let failed = libc::gmtime_r(&seconds, calendar.as_mut_ptr()).is_null();
        #[cfg(windows)]
        let failed = libc::gmtime_s(calendar.as_mut_ptr(), &seconds) != 0;
        if failed {
            return Err(io::Error::last_os_error());
        }
        calendar.assume_init()
    };
    Ok(format!(
        "{:04}-{:02}-{:02}",
        date.tm_year + 1900,
        date.tm_mon + 1,
        date.tm_mday
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use clast_browser_engine::PageSnapshot;

    const EVENT: &str =
        r#"{"id":"e","at":0,"session":"w1","op":"click","outcome":"done","duration_ms":0}"#;

    #[test]
    fn a_snapshot_parses_names_as_json_and_only_uses_refs_from_attributes() {
        let snapshot = r#"
  - button "A \"quote\" [ref=wrong]" [ref=e1~4.2] [disabled]
  - link [ref=e2]: "value [ref=wrong]"
  - textbox "No ref" : "[ref=wrong]"
  - text "A literal [ref=wrong]"
"#;
        assert_eq!(
            scope::refs(snapshot)
                .map(|r| (r.role, r.name, r.reference, r.frame))
                .collect::<Vec<_>>(),
            [
                (
                    "button",
                    Some(r#"A "quote" [ref=wrong]"#.into()),
                    "e1~4.2",
                    None
                ),
                ("link", None, "e2", None),
            ],
        );
    }

    #[test]
    fn known_values_are_stable_and_redacted_without_rewriting_replacements() {
        let mut values = Values::default();
        assert_eq!(values.variable("long secret"), "{value_1}");
        assert_eq!(values.variable("secret"), "{value_2}");
        assert_eq!(values.variable("long secret"), "{value_1}");
        assert!(values.locator_contains_value("Show long secret"));
        let mut raw = "https://fixture.test/long secret?other=secret".to_owned();
        values.replace(&mut raw);
        assert_eq!(raw, "https://fixture.test/{value_1}?other={value_2}");
        let mut encoded = "https://fixture.test?q=long+secret".to_owned();
        values.replace(&mut encoded);
        assert_eq!(encoded, "{value_1}");
        let mut mixed = "https://fixture.test?q=%73ecret&raw=secret".to_owned();
        values.replace(&mut mixed);
        assert_eq!(mixed, "{value_2}");
    }

    #[test]
    fn short_input_is_redacted_only_with_boundaries_and_roles_stay_intact() {
        let mut values = Values::default();
        values.variable("e");
        values.variable("1");
        values.variable("textbox");
        let mut event: JournalEvent = serde_json::from_str(
            r#"{"id":"e","at":0,"session":"w1","op":"click","outcome":"done","duration_ms":0,
                "target":{"role":"textbox","name":"Save 123"},
                "url":"https://fixture.test:8143/?q=e&x=1"}"#,
        )
        .unwrap();
        scrub(&mut event, &values, None, &[]);
        let target = event.target.unwrap();
        assert_eq!(target.role.as_deref(), Some("textbox"));
        assert_eq!(target.name.as_deref(), Some("Save 123"));
        assert_eq!(
            event.url.as_deref(),
            Some("https://fixture.test:8143/?q={value_1}&x={value_2}")
        );
        assert!(values.locator_contains_value("e"));
        assert!(values.locator_contains_value("Label (1)"));
        assert!(!values.locator_contains_value("cé1"));
        let mut encoded = "https://fixture.test:8143/?q=%61%65".to_owned();
        let original = encoded.clone();
        values.replace(&mut encoded);
        assert_eq!(encoded, original);
        let mut encoded = "https://fixture.test:8143/?q=%65".to_owned();
        values.replace(&mut encoded);
        assert_eq!(encoded, "{value_1}");
        let mut mixed = "https://fixture.test/?q=%65&x=e%61".to_owned();
        values.replace(&mut mixed);
        assert_eq!(mixed, "{value_1}");
        let mut unrelated = "https://fixture.test/?q=e&x=%61".to_owned();
        values.replace(&mut unrelated);
        assert_eq!(unrelated, "https://fixture.test/?q={value_1}&x=%61");
    }

    #[test]
    fn a_locator_name_ending_in_a_cut_off_start_of_a_value_is_dropped() {
        let mut values = Values::default();
        let long = "x".repeat(300);
        values.variable(&long);
        // WebKit cuts names at 256 units: the name holds only a start.
        assert!(values.locator_contains_value(&format!("Note {}", &long[..250])));
        assert!(values.locator_contains_value(&format!("Note {} …", &long[..250])));
        values.variable("hunter22");
        assert!(values.locator_contains_value("Password hunt"));
        // A start that does not end the name, or is under MIN_CUT long,
        // is ordinary text.
        assert!(!values.locator_contains_value("Password hunt now"));
        assert!(!values.locator_contains_value("Search hun"));
    }

    #[test]
    fn css_escaped_secrets_and_inputs_never_survive_in_selectors() {
        assert_eq!(css_unescape(r"p\'ass\77 ord\"), "p'assword");
        assert_eq!(css_unescape(r"\0070 x"), "px");
        let event = |css: &str| JournalEvent {
            target: Some(JournalTarget {
                role: Some("button".into()),
                css: Some(css.into()),
                ..JournalTarget::default()
            }),
            ..serde_json::from_str(
                r#"{"id":"e","at":0,"session":"w1","op":"click","outcome":"done","duration_ms":0}"#,
            )
            .unwrap()
        };
        let secret = secrets::Redactor::from_values(["p'assword"].into_iter()).unwrap();
        let mut values = Values::default();
        values.variable("typed-text");
        for (css, expected) in [
            (r"[data-token='p\'assword']", Some(SECRET_MARK)),
            (r"[data-token='p\27 assword']", Some(SECRET_MARK)),
            (r"[title='typed\-text']", None),
            (r"#a\.b", Some(r"#a\.b")),
        ] {
            let mut e = event(css);
            scrub(&mut e, &values, Some(&secret), &[]);
            let line = serde_json::to_string(&e).unwrap();
            assert!(
                !line.contains("assword") && !line.contains("typed"),
                "{line}"
            );
            assert_eq!(e.target.unwrap().css.as_deref(), expected, "{css}");
        }
    }

    #[test]
    fn a_typed_password_is_hidden_in_a_host_that_encodes_it() {
        let password = "bücher22".to_owned();
        let mut values = Values::default();
        values.variable(&password);
        let mut event: JournalEvent = serde_json::from_str(
            r#"{"id":"e","at":0,"session":"w1","op":"click","outcome":"done","duration_ms":0,
                "url":"http://xn--bcher22-n2a.test/",
                "target":{"role":"button","frame":"http://xn--bcher22-n2a.test"}}"#,
        )
        .unwrap();
        scrub(&mut event, &values, None, &[password]);
        assert_eq!(event.url.as_deref(), Some(SECRET_MARK));
        let line = serde_json::to_string(&event).unwrap();
        assert!(!line.contains("bcher22"), "{line}");
        assert!(event.target.as_ref().unwrap().frame.is_some());
        // Elsewhere in an address it is its variable.
        event.url = Some("http://a.test/?q=bücher22".into());
        scrub(&mut event, &values, None, &["bücher22".into()]);
        assert_eq!(event.url.as_deref(), Some("http://a.test/?q={value_1}"));
    }

    #[test]
    fn past_the_value_bound_input_fields_actions_and_urls_are_dropped() {
        let mut values = Values::default();
        for i in 0..MAX_VALUES {
            values.variable(&format!("value {i}"));
        }
        assert!(!values.overflowed);
        assert_eq!(
            values.variable("one more"),
            format!("{{value_{}}}", MAX_VALUES + 1)
        );
        assert!(values.overflowed);
        assert_eq!(values.indices.len(), MAX_VALUES);
        assert!(values.locator_contains_value("Save"));
        let mut event: JournalEvent = serde_json::from_str(
            r#"{"id":"e","at":0,"session":"w1","op":"workflow","outcome":"done","duration_ms":0,
                "action":"one more","url":"https://one-more.test/path",
                "target":{"role":"button","name":"Save","css":"[value='one more']"},
                "steps":[{"step":"navigate","url":"https://one-more.test/path"},
                         {"step":"click","target":{"css":"[value='one more']"}}]}"#,
        )
        .unwrap();
        scrub(&mut event, &values, None, &[]);
        assert!(event.url.is_none() && event.action.is_none());
        let steps = serde_json::to_value(event.steps).unwrap();
        assert!(steps[0].get("url").is_none());
        assert!(steps[1].get("target").is_none());
        let target = event.target.unwrap();
        assert_eq!(target.role.as_deref(), Some("button"));
        assert!(target.name.is_none() && target.css.is_none());
        let mut big = Values::default();
        big.variable(&"y".repeat(MAX_VALUE_BYTES + 1));
        assert!(big.overflowed && big.indices.is_empty());
    }

    #[test]
    fn a_refused_setup_leaves_no_trace_and_a_kept_one_stays_out_of_the_history() {
        let storage = |values: Vec<String>| {
            let items = values.into_iter().enumerate();
            SetupItem::LocalStorage(clast_browser_protocol::SetupStorage {
                origin: "http://a.test".into(),
                items: items.map(|(n, v)| (n.to_string(), v)).collect(),
            })
        };
        let title = |text: &str| Event::TitleChanged {
            tab: "t1".into(),
            url: format!("http://a.test/?q={text}"),
            title: clast_browser_protocol::Untrusted {
                origin: "http://a.test".into(),
                nonce: String::new(),
                text: text.into(),
            },
        };
        let session = Session::default();
        let kept = |text: &str| {
            let event = title(text);
            let kept = session.for_history(&event).map(|e| format!("{e:?}"));
            kept.map(|e| e.contains(text))
        };
        session.remember_setup(&storage(vec!["first-value".into()]));
        let many = (0..17).map(|n| format!("{n}-").repeat(8 << 10)).collect();
        let refused = session.remember_setup(&storage(many));
        assert_eq!(kept("anything"), None, "some values are not known");
        session.forget_setup(refused);
        assert_eq!(kept("anything"), Some(true));
        // Another item with the same value keeps it hidden.
        let refused = session.remember_setup(&storage(vec!["second-value".into()]));
        session.remember_setup(&storage(vec!["second-value".into()]));
        session.forget_setup(refused);
        assert_eq!(kept("second-value"), Some(false));
        assert_eq!(kept("first-value"), Some(false));
        let values = lock(&session.values);
        assert!(!values.lost());
        assert_eq!(values.setup_bytes, "first-valuesecond-value".len());
    }

    #[test]
    fn workflow_secret_bounds_trigger_the_same_overflow_fallback() {
        let mut values = Values::default();
        let secrets: Vec<_> = (0..MAX_SECRETS)
            .map(|i| SecretValue(format!("secret {i}")))
            .collect();
        values.remember_secrets(secrets.iter());
        values.remember_secrets(secrets.iter());
        assert!(!values.overflowed);
        assert_eq!(values.workflow_values.len(), MAX_SECRETS);
        values.remember_secrets([SecretValue("another".into())].iter());
        assert!(values.overflowed);
        assert_eq!(values.workflow_values.len(), MAX_SECRETS);
        let mut big = Values::default();
        big.remember_secrets([SecretValue("x".repeat(MAX_SECRET_BYTES + 1))].iter());
        assert!(big.overflowed && big.workflow_values.is_empty());
    }

    #[test]
    fn scoped_refs_merge_only_at_the_same_revision() {
        let session = Session::default();
        let cache = |revision, reference| {
            session.snapshot(
                "t1",
                &PageSnapshot {
                    held: None,
                    revision,
                    url: format!("https://fixture.test/{revision}"),
                    text: format!("- button [ref={reference}]\n"),
                },
                &[],
                true,
            );
        };
        cache(2, "e2");
        cache(2, "e3");
        cache(1, "e1");
        {
            let snapshots = lock(&session.snapshots);
            let current = &snapshots["t1"];
            assert_eq!(current.revision, 2);
            assert_eq!(current.refs.len(), 2);
            assert!(current.refs.contains_key("e2") && current.refs.contains_key("e3"));
        }
        cache(3, "e4");
        let snapshots = lock(&session.snapshots);
        let current = &snapshots["t1"];
        assert_eq!(current.url, "https://fixture.test/3");
        assert_eq!(current.refs.len(), 1);
        assert!(current.refs.contains_key("e4"));
    }

    /// Parts of a page are read one by one while a field's value changes.
    #[test]
    fn a_target_hides_a_secret_whole_whichever_password_was_in_a_field() {
        let state = tempfile::tempdir().unwrap();
        let (journal, session) = (Journal::new(state.path(), &[]), Session::default());
        session.remember_secrets([SecretValue("my-ab-data-key".into())].iter());
        let read = |reference: &str, name, field: &str| {
            let snap = PageSnapshot {
                held: None,
                revision: 1,
                url: "https://shop.test".into(),
                text: format!("- button \"{name}\" [ref={reference}]\n"),
            };
            session.snapshot("t1", &snap, &[field.to_owned()], true);
        };
        read("e1", "Copy my-[secret]b-d[secret]t[secret]-key", "a");
        read("e2", "Copy my-[secret]-data-key", "ab");
        read("e3", "Copy my-ab-data-key", "");
        read("e4", "Copy my-[secret]ata-key", "ab-d");
        let named = |reference: &str| {
            let click = Op::Click {
                tab: "t1".into(),
                r#ref: reference.into(),
            };
            let pending = Pending::new(&journal, &session, "w1", Some("t1"), &click, None, None);
            let mut pending = pending.unwrap();
            let held = ["a", "ab", "ab-d"].map(str::to_owned);
            pending.hide(held.into(), BTreeSet::new());
            let event = pending.finish(&session, &Ok(Reply::Done), None).unwrap();
            event.target.and_then(|t| t.name)
        };
        for reference in ["e1", "e2", "e3", "e4"] {
            assert_eq!(named(reference).as_deref(), Some(SECRET_MARK));
        }
        // However many reads there were, each name stays.
        for n in 0..100 {
            read(&format!("e{}", n + 10), "Go", &n.to_string());
        }
        assert_eq!(named("e10").as_deref(), Some("Go"));
        assert_eq!(named("e1").as_deref(), Some(SECRET_MARK));
        // More than is kept for a read: what the engine left is not known.
        read("e5", "Copy my-[secret]-data-key", &"x".repeat(HIDDEN_BYTES));
        assert_eq!(named("e5").as_deref(), Some(SECRET_MARK));
    }

    #[test]
    fn what_is_kept_of_256_passwords_is_bounded_for_a_read_and_a_page() {
        let session = Session::default();
        let passwords = |first: usize| -> Vec<_> {
            let long = |i| format!("{i:05}{}", "x".repeat(60));
            (first..first + 256).map(long).collect()
        };
        let read = |held: &[String], revision, scoped| {
            let snap = PageSnapshot {
                held: None,
                revision,
                url: "https://shop.test".into(),
                text: "- button \"Go\" [ref=e1]\n".into(),
            };
            session.snapshot("t1", &snap, held, scoped)
        };
        let held = passwords(0);
        let first = read(&held, 1, true).unwrap();
        for (revision, scoped) in [(1, true), (1, false), (2, false)] {
            let next = read(&held, revision, scoped).unwrap();
            assert!(Arc::ptr_eq(&first, &next));
        }
        // Others at each read of a part, until the page is read as a whole.
        let kept = (1..100).filter(|i| read(&passwords(*i), 2, true).is_some());
        assert!((10..64).contains(&kept.count()));
        assert!(read(&passwords(100), 2, false).is_some());
    }

    #[tokio::test]
    async fn reads_complete_even_when_the_writer_queue_is_full() {
        let state = tempfile::tempdir().unwrap();
        let journal = Journal::new(state.path(), &[]);
        let (writer, mut queued) = mpsc::channel(1);
        let (flushed, _) = oneshot::channel();
        writer.try_send(Command::Flush(flushed)).unwrap();
        assert!(journal.writer.set(writer).is_ok());
        fs::create_dir(&journal.dir).unwrap();
        fs::write(
            journal.dir.join("2026-11-27-w1.jsonl"),
            format!("{EVENT}\n"),
        )
        .unwrap();
        // The writer receiver is deliberately never polled during either read.
        tokio::time::timeout(Duration::from_secs(2), async {
            let list = journal.read(Query::List).await.unwrap();
            assert!(matches!(list, Reply::JournalList { days } if days.len() == 1));
            let show = journal.read(Query::Show("w1".into(), None)).await.unwrap();
            assert!(matches!(show, Reply::JournalShow { events, next: None } if events.len() == 1));
        })
        .await
        .expect("read waited for the writer");
        assert!(matches!(queued.try_recv(), Ok(Command::Flush(_))));
    }

    #[tokio::test(start_paused = true)]
    async fn appends_time_out_and_count_a_drop_when_the_queue_is_full() {
        let journal = Journal::new(Path::new("/unused"), &[]);
        let (writer, mut queued) = mpsc::channel(1);
        let (flushed, _) = oneshot::channel();
        writer.try_send(Command::Flush(flushed)).unwrap();
        assert!(journal.writer.set(writer).is_ok());
        let before = DROPPED_EVENTS.load(Ordering::Relaxed);
        let event = serde_json::from_str(EVENT).unwrap();
        tokio::time::timeout(Duration::from_secs(2), journal.append(event))
            .await
            .expect("append exceeded the enqueue deadline");
        assert_eq!(DROPPED_EVENTS.load(Ordering::Relaxed), before + 1);
        assert!(matches!(queued.try_recv(), Ok(Command::Flush(_))));
        assert!(matches!(
            queued.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
    }

    #[test]
    fn a_day_removed_after_listing_is_skipped() {
        let state = tempfile::tempdir().unwrap();
        let path = state.path().join("2026-11-27-w1.jsonl");
        fs::write(&path, format!("{EVENT}\n")).unwrap();
        let files = days(state.path()).unwrap();
        fs::remove_file(path).unwrap();
        let reply = show(files, "w1", None).unwrap();
        assert!(matches!(reply, Reply::JournalShow { events, next: None } if events.is_empty()));
    }

    #[test]
    fn trimming_keeps_the_last_complete_lines_and_the_last_write_time() {
        let state = tempfile::tempdir().unwrap();
        let path = state.path().join("2026-11-27-w1.jsonl");
        fs::write(&path, "old\nnew\nlatest\nunfinished").unwrap();
        let file = days(state.path()).unwrap().pop().unwrap();
        assert_eq!(file.trim(11).unwrap(), 11);
        assert_eq!(fs::read_to_string(&path).unwrap(), "new\nlatest\n");
        assert_eq!(
            fs::metadata(&path).unwrap().modified().unwrap(),
            file.modified
        );
    }

    #[test]
    fn secret_scrub_keeps_json_valid_and_drops_locator_names_with_input() {
        let journal = Journal::new(Path::new("/unused"), &[]);
        let session = Session::default();
        lock(&session.values).variable("my private note");
        let redactor = secrets::Redactor::new(&[("quote".into(), SecretValue("\"".into()))].into());
        let op = Op::Click {
            tab: "t1".into(),
            r#ref: "e1".into(),
        };
        let mut pending =
            Pending::new(&journal, &session, "w1", Some("t1"), &op, None, redactor).unwrap();
        pending.event.target = Some(JournalTarget {
            role: Some("textbox".into()),
            name: Some("Label for my private note".into()),
            css: Some(r#"[title="private"]"#.into()),
            ..JournalTarget::default()
        });
        let event = pending.finish(&session, &Ok(Reply::Done), None).unwrap();
        let line = serde_json::to_string(&event).unwrap();
        assert!(!line.contains("private"), "{line}");
        let parsed: JournalEvent = serde_json::from_str(&line).unwrap();
        let target = parsed.target.unwrap();
        assert!(target.name.is_none());
        assert_eq!(target.css.as_deref(), Some(SECRET_MARK));
    }

    #[test]
    fn an_address_hides_a_password_whose_start_was_typed() {
        let mut journal = Journal::new(Path::new("/unused"), &[]);
        Arc::get_mut(&mut journal.settings).unwrap().full_urls = true;
        for (typed, password, shown) in [
            // The user name is the start of the password.
            (["hunter", "Hunter22"], "Hunter22", SECRET_MARK),
            (["hunter", "other"], "Hunter22", SECRET_MARK),
            (["hunter", " hunter22 "], " hunter22 ", SECRET_MARK),
            // A short one is all of a parameter.
            (["hunter", "other"], "A1", SECRET_MARK),
            // Typed as the host has it, it is a replay's variable.
            (
                ["hunter", "hunter22"],
                "hunter22",
                "https://{value_2}.test/",
            ),
        ] {
            let session = Session::default();
            for value in typed {
                lock(&session.values).variable(value);
            }
            let op = Op::Navigate {
                tab: "t1".into(),
                url: match password {
                    "A1" => "https://a.test/?pin=A1&n=2".into(),
                    _ => "https://hunter22.test/".into(),
                },
            };
            let mut pending =
                Pending::new(&journal, &session, "w1", Some("t1"), &op, None, None).unwrap();
            pending.hide(vec![password.into()], BTreeSet::new());
            let event = pending.finish(&session, &Ok(Reply::Done), None).unwrap();
            assert_eq!(event.url.as_deref(), Some(shown), "{typed:?}");
        }
    }

    /// It is all of the second label, and only starts the first.
    #[test]
    fn a_short_password_no_call_typed_leaves_other_labels() {
        let journal = Journal::new(Path::new("/unused"), &[]);
        let session = Session::default();
        let click = Op::Click {
            tab: "t1".into(),
            r#ref: "e1".into(),
        };
        for (label, kept) in [
            ("12 items", "12 items"),
            ("12\" display", "12\" display"),
            ("12", SECRET_MARK),
        ] {
            let mut pending =
                Pending::new(&journal, &session, "w1", Some("t1"), &click, None, None).unwrap();
            pending.describe(Described {
                label: Some(label.into()),
                ..Described::default()
            });
            pending.hide(vec!["12".into()], BTreeSet::new());
            let event = pending.finish(&session, &Ok(Reply::Done), None).unwrap();
            assert_eq!(event.target.unwrap().label.as_deref(), Some(kept));
        }
    }

    #[test]
    fn a_described_target_keeps_its_label_and_drops_text_with_a_typed_value() {
        let journal = Journal::new(Path::new("/unused"), &[]);
        let session = Session::default();
        let fill = Op::Fill {
            tab: "t1".into(),
            r#ref: "e1".into(),
            text: "fictional-typed-value".into(),
        };
        let mut pending =
            Pending::new(&journal, &session, "w1", Some("t1"), &fill, None, None).unwrap();
        pending.describe(Described {
            label: Some("Email".into()),
            text: None,
            test_id: Some("email".into()),
        });
        let event = pending.finish(&session, &Ok(Reply::Done), None).unwrap();
        let target = event.target.unwrap();
        assert_eq!(target.label.as_deref(), Some("Email"));
        assert_eq!(target.test_id.as_deref(), Some("email"));

        let click = Op::Click {
            tab: "t1".into(),
            r#ref: "e2".into(),
        };
        let mut pending =
            Pending::new(&journal, &session, "w1", Some("t1"), &click, None, None).unwrap();
        pending.describe(Described {
            label: Some("Send".into()),
            text: Some("Send to fictional-typed-value".into()),
            test_id: None,
        });
        let event = pending.finish(&session, &Ok(Reply::Done), None).unwrap();
        let target = event.target.unwrap();
        assert_eq!(target.label.as_deref(), Some("Send"));
        assert_eq!(target.text, None, "text with the typed value is dropped");

        // A test id cut short inside a long typed value is dropped too.
        let long = "fictional-long-token-".repeat(5);
        let fill = Op::Fill {
            tab: "t1".into(),
            r#ref: "e3".into(),
            text: long.clone(),
        };
        Pending::new(&journal, &session, "w1", Some("t1"), &fill, None, None).unwrap();
        let mut pending =
            Pending::new(&journal, &session, "w1", Some("t1"), &click, None, None).unwrap();
        pending.describe(Described {
            label: None,
            text: None,
            test_id: Some(format!("row-{}", &long[..60])),
        });
        let event = pending.finish(&session, &Ok(Reply::Done), None).unwrap();
        assert_eq!(event.target, None, "{:?}", event.target);

        // No snapshot was kept: the engine says the target is in a frame. A
        // typed value in the origin is hidden, the frame is not.
        let fill = Op::Fill {
            tab: "t1".into(),
            r#ref: "e3".into(),
            text: "PrivateValue".into(),
        };
        Pending::new(&journal, &session, "w1", Some("t1"), &fill, None, None).unwrap();
        for (origin, shown) in [
            ("https://pay.test", "https://pay.test"),
            ("https://privatevalue.test", SECRET_MARK),
            ("https://fictional-typed-value.test", SECRET_MARK),
        ] {
            let mut pending =
                Pending::new(&journal, &session, "w1", Some("t1"), &click, None, None).unwrap();
            pending.describe(Described {
                test_id: Some("go".into()),
                ..Described::default()
            });
            pending.in_frame(origin.into());
            let event = pending.finish(&session, &Ok(Reply::Done), None).unwrap();
            let target = event.target.unwrap();
            assert_eq!(target.test_id.as_deref(), Some("go"));
            assert_eq!(target.frame.as_deref(), Some(shown));
        }

        // The snapshot hid a password that no call typed: the engine's
        // answer does not bring it back.
        session.snapshot(
            "t1",
            &PageSnapshot {
                held: None,
                revision: 1,
                url: "https://shop.test".into(),
                text: "- document \"Shop\"\n  \
                       - Iframe \"Pay\" [frame=https://[secret].test]\n    \
                       - button \"Copy [secret]\" [ref=e2]\n"
                    .into(),
            },
            &[],
            false,
        );
        let mut pending =
            Pending::new(&journal, &session, "w1", Some("t1"), &click, None, None).unwrap();
        pending.in_frame("https://hunter22.test".into());
        let event = pending.finish(&session, &Ok(Reply::Done), None).unwrap();
        let target = event.target.unwrap();
        assert_eq!(target.name.as_deref(), Some("Copy [secret]"));
        assert_eq!(target.frame.as_deref(), Some("https://[secret].test"));
    }

    #[test]
    fn utc_day_rolls_at_utc_midnight() {
        assert_eq!(utc_day(86_399_999).unwrap(), "1970-01-01");
        assert_eq!(utc_day(86_400_000).unwrap(), "1970-01-02");
    }
}
