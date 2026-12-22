//! Browsing history (#97): each top-level document a tab commits, kept in
//! the state directory and attributed to the person, a session's agent,
//! or an app grant. Only the owner token lists, searches, deletes or clears
//! it, and it is never exposed over MCP.
//!
//! Attribution, per commit, first match wins:
//! 1. The person's: the host reports it started the navigation, the person
//!    holds the tab ([`Event::TakenOver`]), or a call from the person's app
//!    on that tab is running. While an app grant holds the tab, commits
//!    belong to that grant unless the host reports a navigation.
//! 2. An agent's or app grant's: its call on the tab is running. A call counts
//!    from its request until its tab's navigation settles after the reply,
//!    or [`LINGER`] after the reply, since an engine may report the commit
//!    a little after answering.
//! 3. Otherwise the tab's previous commit's. A new tab is its creator's
//!    when a call opened it. Engines name no opener for a tab a page
//!    opened, so such a tab takes the attribution of a call running in the
//!    workspace, else of the workspace's last commit.
//!
//! With `history.record_agents = "off"`, agent and app commits are omitted
//! from storage but still count for rule 3.

use clast_browser_os::files::Private as _;
use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use clast_browser_protocol::settings::{Key, Parsed, Setting};
use clast_browser_protocol::{Event, HistoryEntry, LoadState};
use serde::{Deserialize, Serialize};

use crate::lock;

/// How long a call still claims its tab's commits after its reply.
const LINGER: Duration = Duration::from_secs(1);

const FILE_NAME: &str = "history.jsonl";
const DEFAULT_LIMIT: usize = 100;
const MAX_LIMIT: usize = 1000;

/// Who a commit belongs to.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum By {
    Person,
    /// A session's agent, by session id.
    Agent(String),
    App {
        workspace: String,
        grant: String,
    },
}

/// One line of the history file: a visit, or the title its page reported.
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum Line {
    Visit(HistoryEntry),
    Title { title_of: String, title: String },
}

/// The stored history, for the whole service.
pub(crate) struct History {
    path: PathBuf,
    record_agents: bool,
    retention: Option<Duration>,
    entries: Mutex<Entries>,
}

#[derive(Default)]
struct Entries {
    /// Oldest first.
    list: Vec<HistoryEntry>,
    /// Lines in the file no entry needs since it was last rewritten: old
    /// titles and expired visits.
    obsolete: usize,
    /// Recent clears in this run, `(since, when)` in Unix milliseconds.
    clears: Vec<(u64, u64)>,
}

/// Clears remembered for visits that were held through them.
const MAX_CLEARS: usize = 16;

/// Obsolete lines the file may hold, at least, before a rewrite drops them.
const MAX_OBSOLETE_LINES: usize = 1000;

impl History {
    /// Reads what an earlier run kept in `state`.
    pub(crate) fn new(state: &Path, settings: &[Setting]) -> Self {
        let parsed = |key: Key| {
            let value = settings.iter().find(|s| s.key == key.name());
            value
                .and_then(|v| key.parse(&v.value).ok())
                .unwrap_or_else(|| key.parse(key.default_text()).expect("valid default"))
        };
        let Parsed::Time(retention) = parsed(Key::HistoryRetention) else {
            unreachable!()
        };
        let history = Self {
            path: state.join(FILE_NAME),
            record_agents: parsed(Key::HistoryRecordAgents) == Parsed::Switch(true),
            retention,
            entries: Mutex::default(),
        };
        // A file with obsolete titles or a line a crash cut short is
        // rewritten whole, so the next append starts on a line of its own.
        let mut untidy = match load(&history.path) {
            Ok((entries, untidy)) => {
                *lock(&history.entries) = entries;
                untidy
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => false,
            Err(e) => {
                eprintln!("clast-browserd: cannot read the history: {e}");
                false
            }
        };
        let mut entries = lock(&history.entries);
        untidy |= history.prune(&mut entries);
        if untidy {
            history.compact(&mut entries);
        }
        drop(entries);
        history
    }

    /// The highest `wN` session number an agent entry names, so new
    /// sessions do not take an id its entries already carry.
    pub(crate) fn last_workspace(&self) -> u64 {
        lock(&self.entries)
            .list
            .iter()
            .filter_map(|e| e.agent.as_deref()?.strip_prefix('w')?.parse().ok())
            .max()
            .unwrap_or(0)
    }

    /// Stores a visit of `url`, unless it is an agent's and agents are not
    /// recorded, or a blank page. Answers the new entry's id.
    #[cfg(test)]
    fn record(&self, url: &str, by: &By) -> Option<String> {
        self.record_at(url, by, unix_ms())
    }

    /// As a visit at `at`, Unix milliseconds.
    fn record_at(&self, url: &str, by: &By, at: u64) -> Option<String> {
        let (agent, app_grant) = match by {
            By::Person => (None, None),
            By::Agent(_) | By::App { .. } if !self.record_agents => return None,
            By::Agent(session) => (Some(session.clone()), None),
            By::App { workspace, grant } => (Some(workspace.clone()), Some(grant.clone())),
        };
        if url.starts_with("about:") {
            return None;
        }
        let mut entries = lock(&self.entries);
        // A visit held for its open call through a clear that covers it.
        if entries
            .clears
            .iter()
            .any(|&(since, when)| since <= at && at < when)
        {
            return None;
        }
        let entry = HistoryEntry {
            // Random, so no id names another entry after a delete.
            id: format!("h{}", &crate::random_hex()[..16]),
            url: url.to_owned(),
            title: String::new(),
            at,
            agent,
            app_grant,
        };
        let id = entry.id.clone();
        self.append(&Line::Visit(entry.clone()));
        // A visit that waited for its open call goes before later ones.
        let place = entries.list.partition_point(|e| e.at <= at);
        entries.list.insert(place, entry);
        self.prune(&mut entries);
        self.compact_if_due(&mut entries);
        Some(id)
    }

    /// Sets the title of entry `id`, while its page is still at `url`.
    fn title(&self, id: &str, url: &str, title: &str) {
        let mut entries = lock(&self.entries);
        let Some(entry) = entries.list.iter_mut().rev().find(|e| e.id == id) else {
            return;
        };
        if entry.url != url || entry.title == title {
            return;
        }
        entry.title = title.to_owned();
        self.append(&Line::Title {
            title_of: id.to_owned(),
            title: title.to_owned(),
        });
        // A page that keeps changing its title would grow the file forever.
        entries.obsolete += 1;
        self.compact_if_due(&mut entries);
    }

    /// Rewrites the file once its obsolete lines (old titles, expired
    /// visits) outnumber its live ones, so the cost of a rewrite is spread
    /// over as many appends.
    fn compact_if_due(&self, entries: &mut Entries) {
        if entries.obsolete > entries.list.len().max(MAX_OBSOLETE_LINES) {
            self.compact(entries);
        }
    }

    /// Newest first; with `text`, the entries whose URL or title holds it.
    pub(crate) fn list(&self, text: Option<&str>, limit: Option<usize>) -> Vec<HistoryEntry> {
        let mut entries = lock(&self.entries);
        self.prune(&mut entries);
        self.compact_if_due(&mut entries);
        let text = text.map(str::to_lowercase).filter(|t| !t.is_empty());
        let matches = |e: &&HistoryEntry| {
            text.as_ref().is_none_or(|t| {
                e.url.to_lowercase().contains(t) || e.title.to_lowercase().contains(t)
            })
        };
        let limit = limit.unwrap_or(DEFAULT_LIMIT).min(MAX_LIMIT);
        entries
            .list
            .iter()
            .rev()
            .filter(matches)
            .take(limit)
            .cloned()
            .collect()
    }

    pub(crate) fn delete(&self, ids: &[String]) -> io::Result<()> {
        self.remove(|e| ids.contains(&e.id))
    }

    /// Removes every entry, or those visited at or after `since`.
    pub(crate) fn clear(&self, since: Option<u64>) -> io::Result<()> {
        self.remove(|e| since.is_none_or(|since| e.at >= since))?;
        // Visits still held for their open calls arrive later; remember
        // the clear so they are not stored (the latest few clears suffice).
        let mut entries = lock(&self.entries);
        entries.clears.push((since.unwrap_or(0), unix_ms()));
        let extra = entries.clears.len().saturating_sub(MAX_CLEARS);
        entries.clears.drain(..extra);
        Ok(())
    }

    /// Removes the entries from the file first, then from memory: a failed
    /// write keeps them, so the caller hears of it and can try again.
    fn remove(&self, gone: impl Fn(&HistoryEntry) -> bool) -> io::Result<()> {
        let mut entries = lock(&self.entries);
        let kept: Vec<_> = entries.list.iter().filter(|e| !gone(e)).cloned().collect();
        // Expired visits still in the file go too, even when none is live.
        if kept.len() != entries.list.len() || entries.obsolete > 0 {
            self.rewrite(&kept)?;
            entries.list = kept;
            entries.obsolete = 0;
        }
        Ok(())
    }

    /// Drops entries older than the retention from memory; their lines stay
    /// in the file until [`History::compact_if_due`]. Whether any went.
    fn prune(&self, entries: &mut Entries) -> bool {
        let Some(retention) = self.retention else {
            return false;
        };
        let oldest = unix_ms().saturating_sub(retention.as_millis() as u64);
        let expired = entries.list.partition_point(|e| e.at < oldest);
        entries.list.drain(..expired);
        entries.obsolete += expired;
        expired > 0
    }

    fn append(&self, line: &Line) {
        let written = open(&self.path, true).and_then(|mut file| {
            let mut text = serde_json::to_vec(line)?;
            text.push(b'\n');
            file.write_all(&text)
        });
        if let Err(e) = written {
            eprintln!("clast-browserd: cannot write the history: {e}");
        }
    }

    /// Rewrites the file from memory, dropping obsolete lines.
    fn compact(&self, entries: &mut Entries) {
        match self.rewrite(&entries.list) {
            Ok(()) => entries.obsolete = 0,
            Err(e) => eprintln!("clast-browserd: cannot write the history: {e}"),
        }
    }

    /// Replaces the file with `list` alone, through a temporary file so a
    /// crash keeps the old or the new one whole.
    fn rewrite(&self, list: &[HistoryEntry]) -> io::Result<()> {
        let temporary = self.path.with_extension("jsonl.tmp");
        let mut file = open(&temporary, false)?;
        for entry in list {
            let mut text = serde_json::to_vec(&Line::Visit(entry.clone()))?;
            text.push(b'\n');
            file.write_all(&text)?;
        }
        file.sync_all()?;
        std::fs::rename(&temporary, &self.path)
    }
}

fn open(path: &Path, append: bool) -> io::Result<File> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    OpenOptions::new()
        .create(true)
        .write(true)
        .append(append)
        .truncate(!append)
        .private()
        .open(path)
}

/// The file's entries, and whether it needs a rewrite: it holds title
/// lines, a line that does not parse (cut short by a crash), or does not
/// end on a newline.
fn load(path: &Path) -> io::Result<(Entries, bool)> {
    // Bytes, line by line: a write cut inside a UTF-8 character spoils its
    // own line only.
    let bytes = std::fs::read(path)?;
    let mut entries = Entries::default();
    let mut untidy = !bytes.is_empty() && !bytes.ends_with(b"\n");
    for line in bytes.split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
        match serde_json::from_slice(line) {
            Ok(Line::Visit(entry)) => entries.list.push(entry),
            Ok(Line::Title { title_of, title }) => {
                untidy = true;
                if let Some(e) = entries.list.iter_mut().rev().find(|e| e.id == title_of) {
                    e.title = title;
                }
            }
            Err(_) => untidy = true,
        }
    }
    // Appended in arrival order; a visit that waited for its open is older.
    entries.list.sort_by_key(|e| e.at);
    Ok((entries, untidy))
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// One workspace's attribution state, fed its event stream in order.
#[derive(Default)]
pub(crate) struct Tabs {
    /// The history and the workspace's session id; unset, nothing counts.
    recorder: OnceLock<(Arc<History>, String)>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// Each tab's last attribution.
    by: HashMap<String, By>,
    /// The workspace's last commit's.
    last: Option<By>,
    /// Who took over each held tab.
    held: HashMap<String, By>,
    /// Each tab's last stored entry, for the title its page reports.
    entry: HashMap<String, Entry>,
    calls: Vec<Call>,
    next_call: u64,
    /// Tabs whose open call answered before the stream announced them.
    opened: HashMap<String, By>,
    /// New tabs that opening calls of different callers could have made:
    /// their commits wait for the call that names the tab.
    waiting: HashMap<String, Vec<Held>>,
    /// Waiting tabs whose latest commit is held, so its title is too.
    waiting_last: HashSet<String>,
    /// Waiting tabs that closed: their held commits still wait for the
    /// call that names the tab, and go unstored if none does.
    closed: HashSet<String>,
}

/// A tab's stored entry and where its document is now.
#[derive(Clone)]
struct Entry {
    id: String,
    /// The URL the entry records: where the document committed.
    committed: String,
    /// Where a same-document change (`pushState`, a fragment) took it
    /// since; its titles are the entry's too.
    moved: Option<String>,
}

impl Entry {
    fn new(id: String, committed: &str) -> Self {
        Self {
            id,
            committed: committed.to_owned(),
            moved: None,
        }
    }

    /// Whether a title reported at `url` is this document's.
    fn shows(&self, url: &str) -> bool {
        self.committed == url || self.moved.as_deref() == Some(url)
    }
}

/// A commit of a tab whose caller is not known yet.
struct Held {
    url: String,
    title: String,
    /// When it committed, Unix milliseconds.
    at: u64,
}

struct Call {
    id: u64,
    /// `None` for a call that names no tab, such as an open.
    tab: Option<String>,
    by: By,
    /// When it answered.
    ended: Option<Instant>,
    /// Its tab committed a document while it ran.
    committed: bool,
    /// That navigation settled while it ran: once it answers, it claims
    /// nothing more.
    settled: bool,
    /// An open bound to `tab` by the stream's announcement, before its
    /// reply named the tab it made.
    provisional: bool,
}

impl Call {
    fn live(&self, now: Instant) -> bool {
        match self.ended {
            None => true,
            Some(t) => !self.settled && now.duration_since(t) < LINGER,
        }
    }
}

/// A running call; dropping it starts its [`LINGER`].
pub(crate) struct Running {
    tabs: Arc<Tabs>,
    id: u64,
}

impl Running {
    /// This open call made `tab`: the tab is its caller's.
    pub(crate) fn opened(&self, tab: &str) {
        let Some((history, _)) = self.tabs.recorder.get() else {
            return;
        };
        let mut state = lock(&self.tabs.state);
        let Some(this) = state.calls.iter().position(|c| c.id == self.id) else {
            return;
        };
        // From now on it is a call on that tab, claiming its commits until
        // they settle. An announcement may have bound it, and an
        // overlapping open of the same caller, to each other's tabs: the
        // reply wins, and the two trade tabs with what each tab's
        // navigation did meanwhile.
        let by = state.calls[this].by.clone();
        if state.calls[this].tab.as_deref() != Some(tab) {
            let other = state
                .calls
                .iter()
                .position(|c| c.provisional && c.id != self.id && c.tab.as_deref() == Some(tab));
            let call = &state.calls[this];
            let mine = (call.tab.clone(), call.committed, call.settled);
            let theirs = match other {
                Some(other) => {
                    let other = &mut state.calls[other];
                    let theirs = (other.committed, other.settled);
                    (other.tab, other.committed, other.settled) = mine;
                    theirs
                }
                None => (false, false),
            };
            let call = &mut state.calls[this];
            call.tab = Some(tab.to_owned());
            (call.committed, call.settled) = theirs;
        }
        state.calls[this].provisional = false;
        if let Some(commits) = state.waiting.remove(tab) {
            state.flush(history, tab, by, commits);
        } else if !state.by.contains_key(tab) {
            state.opened.insert(tab.to_owned(), by);
        }
    }

    /// The call never reached the engine, so it caused no commit: it ends
    /// without lingering.
    pub(crate) fn cancel(self) {
        lock(&self.tabs.state).calls.retain(|c| c.id != self.id);
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let mut state = lock(&self.tabs.state);
        if let Some(call) = state.calls.iter_mut().find(|c| c.id == self.id) {
            call.ended = Some(Instant::now());
        }
    }
}

impl Tabs {
    /// Starts recording the workspace's commits as session `session`.
    pub(crate) fn start(&self, history: Arc<History>, session: String) {
        let _ = self.recorder.set((history, session));
    }

    /// Marks a call that can change `tab` (or open one) as running.
    pub(crate) fn call(self: &Arc<Self>, tab: Option<&str>, by: By) -> Running {
        let mut state = lock(&self.state);
        let now = Instant::now();
        state.calls.retain(|c| c.live(now));
        state.next_call += 1;
        let id = state.next_call;
        state.calls.push(Call {
            id,
            tab: tab.map(str::to_owned),
            by,
            ended: None,
            committed: false,
            settled: false,
            provisional: false,
        });
        Running {
            tabs: self.clone(),
            id,
        }
    }

    /// The browser ended: its tabs are gone.
    pub(crate) fn clear(&self) {
        let mut state = lock(&self.state);
        state.by.clear();
        state.held.clear();
        state.entry.clear();
        state.opened.clear();
        state.waiting.clear();
        state.waiting_last.clear();
        state.closed.clear();
    }

    /// Records an app's hold before the lease announces its takeover.
    pub(crate) fn app_took_over(&self, tab: &str, workspace: &str, grant: &str) {
        lock(&self.state).held.insert(
            tab.to_owned(),
            By::App {
                workspace: workspace.to_owned(),
                grant: grant.to_owned(),
            },
        );
    }

    /// Takes in one event of the workspace's stream. `person`: the host
    /// said the person started this commit.
    pub(crate) fn event(&self, event: &Event, person: bool) {
        let Some((history, session)) = self.recorder.get() else {
            return;
        };
        let mut state = lock(&self.state);
        let now = Instant::now();
        state.release_waiting(history, now, session);
        match event {
            Event::TabOpened { tab, .. } => match state.opened.remove(tab) {
                Some(by) => {
                    state.by.insert(tab.clone(), by);
                }
                None => match state.opened_by(tab, now, session) {
                    Some(by) => {
                        state.by.insert(tab.clone(), by);
                    }
                    None => {
                        state.waiting.insert(tab.clone(), Vec::new());
                    }
                },
            },
            Event::NavigationCommitted { tab, url }
                if !person && !state.held.contains_key(tab) && state.waiting.contains_key(tab) =>
            {
                let commits = state.waiting.get_mut(tab).expect("checked");
                commits.push(Held {
                    url: url.clone(),
                    title: String::new(),
                    at: unix_ms(),
                });
                state.waiting_last.insert(tab.clone());
            }
            Event::TitleChanged { tab, title, url } if state.waiting_last.contains(tab) => {
                let commits = state.waiting.get_mut(tab).expect("waiting");
                if let Some(last) = commits.last_mut().filter(|h| h.url == *url) {
                    last.title = title.text.clone();
                }
            }
            Event::NavigationCommitted { tab, url } => {
                // On a waiting tab this is the person's commit: it is
                // theirs, and the held ones still wait for their open call.
                state.waiting_last.remove(tab);
                let by = state.commit_by(tab, person, now, session);
                state.commit(history, tab, url, by, unix_ms());
            }
            Event::UrlChanged { tab, url } => {
                if let Some(entry) = state.entry.get_mut(tab) {
                    entry.moved = Some(url.clone());
                }
            }
            Event::TitleChanged { tab, title, url } => {
                if let Some(entry) = state.entry.get(tab).filter(|e| e.shows(url)) {
                    history.title(&entry.id, &entry.committed, &title.text);
                }
            }
            Event::LoadState {
                tab,
                state: LoadState::Complete,
            }
            | Event::NavigationFailed { tab, .. } => {
                // Its navigation settled: ended calls stop claiming it, and
                // running ones that saw it commit stop once they answer.
                state
                    .calls
                    .retain(|c| c.ended.is_none() || c.tab.as_ref() != Some(tab));
                for call in &mut state.calls {
                    if call.tab.as_ref() == Some(tab) && call.committed {
                        call.settled = true;
                    }
                }
            }
            Event::TakenOver { tab } => {
                state.held.entry(tab.clone()).or_insert(By::Person);
            }
            Event::HandedBack { tab, .. } => {
                state.held.remove(tab);
            }
            Event::TabClosed { tab } => {
                // Held commits keep waiting for the call that names the
                // tab: any other caller could be the wrong one.
                if state.waiting.contains_key(tab) {
                    state.closed.insert(tab.clone());
                }
                state.forget(tab);
            }
            _ => {}
        }
    }
}

impl State {
    /// Rules 1 to 3 for a commit on `tab`.
    fn commit_by(&self, tab: &str, person: bool, now: Instant, session: &str) -> By {
        if person {
            return By::Person;
        }
        if let Some(by) = self.held.get(tab) {
            return by.clone();
        }
        let calls = || {
            self.calls
                .iter()
                .filter(|c| c.tab.as_deref() == Some(tab) && c.live(now))
        };
        if calls().any(|c| c.by == By::Person) {
            return By::Person;
        }
        if let Some(call) = calls().next_back() {
            return call.by.clone();
        }
        self.by
            .get(tab)
            .cloned()
            .unwrap_or_else(|| self.fallback(now, session))
    }

    /// A new tab the stream announces before its open call answered: the
    /// caller of the running open calls when they all have the same caller,
    /// binding one of them to `tab` so it claims the tab's commits until
    /// they settle; `None` when callers differ, so only the call's answer
    /// can tell; [`State::fallback`] when no open call runs.
    fn opened_by(&mut self, tab: &str, now: Instant, session: &str) -> Option<By> {
        let mut openers = self
            .calls
            .iter()
            .enumerate()
            .filter(|(_, c)| c.tab.is_none() && c.live(now));
        let Some((first, call)) = openers.next() else {
            return Some(self.fallback(now, session));
        };
        if openers.any(|(_, c)| c.by != call.by) {
            return None;
        }
        let call = &mut self.calls[first];
        call.tab = Some(tab.to_owned());
        call.provisional = true;
        Some(call.by.clone())
    }

    /// Stores a commit on `tab` as `by`'s.
    fn commit(&mut self, history: &History, tab: &str, url: &str, by: By, at: u64) {
        match history.record_at(url, &by, at) {
            Some(id) => self.entry.insert(tab.to_owned(), Entry::new(id, url)),
            None => self.entry.remove(tab),
        };
        self.by.insert(tab.to_owned(), by.clone());
        self.last = Some(by);
        for call in &mut self.calls {
            if call.ended.is_none() && call.tab.as_deref() == Some(tab) {
                call.committed = true;
            }
        }
    }

    /// Stores a waiting tab's commits as `by`'s, at the times they came.
    fn flush(&mut self, history: &History, tab: &str, by: By, commits: Vec<Held>) {
        // A commit the person made since stays the tab's latest.
        // A closed tab forgot its attribution, but not that commit.
        let later = !self.waiting_last.remove(tab)
            && (self.by.contains_key(tab) || self.closed.contains(tab));
        let kept = later.then(|| {
            let entry = self.entry.get(tab).cloned();
            (self.by.get(tab).cloned(), entry, self.last.clone())
        });
        self.by.insert(tab.to_owned(), by.clone());
        for held in commits {
            self.commit(history, tab, &held.url, by.clone(), held.at);
            if let (Some(entry), false) = (self.entry.get(tab), held.title.is_empty()) {
                history.title(&entry.id, &held.url, &held.title);
            }
        }
        if let Some((latest, entry, last)) = kept {
            if let Some(latest) = latest {
                self.by.insert(tab.to_owned(), latest);
            }
            match entry {
                Some(entry) => self.entry.insert(tab.to_owned(), entry),
                None => self.entry.remove(tab),
            };
            self.last = last;
        }
        if self.closed.remove(tab) {
            self.forget(tab);
        }
    }

    /// Waiting tabs whose open calls all ended without naming them (a
    /// failed open) are no longer ambiguous: they get [`State::fallback`].
    /// Closed ones lose their held commits, since the fallback could be
    /// another caller's.
    fn release_waiting(&mut self, history: &History, now: Instant, session: &str) {
        let opening = self.calls.iter().any(|c| c.tab.is_none() && c.live(now));
        if opening || self.waiting.is_empty() {
            return;
        }
        let by = self.fallback(now, session);
        for (tab, commits) in std::mem::take(&mut self.waiting) {
            if self.closed.remove(&tab) {
                self.waiting_last.remove(&tab);
                continue;
            }
            self.flush(history, &tab, by.clone(), commits);
        }
    }

    /// Drops what is known of a tab that closed, except its held commits.
    fn forget(&mut self, tab: &str) {
        self.by.remove(tab);
        self.held.remove(tab);
        self.entry.remove(tab);
        self.opened.remove(tab);
    }

    /// A call running in the workspace, else its last commit's, else its
    /// agent's.
    fn fallback(&self, now: Instant, session: &str) -> By {
        let running = self.calls.iter().rev().find(|c| c.live(now));
        running
            .map(|c| c.by.clone())
            .or_else(|| self.last.clone())
            .unwrap_or_else(|| By::Agent(session.to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn history(dir: &Path, toml: &[(&str, &str)]) -> Arc<History> {
        let settings: Vec<Setting> = toml
            .iter()
            .map(|(key, value)| Setting {
                key: (*key).into(),
                value: (*value).into(),
                source: clast_browser_protocol::settings::Source::File,
            })
            .collect();
        Arc::new(History::new(dir, &settings))
    }

    #[test]
    fn titles_and_deletes_survive_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let first = history(dir.path(), &[]);
        let a = first.record("http://a/", &By::Person).unwrap();
        first.title(&a, "http://a/", "A");
        first.title(&a, "http://other/", "not a's");
        let b = first.record("http://b/", &By::Person).unwrap();
        first.delete(&[b]).unwrap();
        assert!(first.record("about:blank", &By::Person).is_none());

        let again = history(dir.path(), &[]);
        let listed = again.list(None, None);
        assert_eq!(listed.len(), 1, "{listed:?}");
        assert_eq!(
            (listed[0].url.as_str(), listed[0].title.as_str()),
            ("http://a/", "A")
        );
    }

    #[test]
    fn a_delete_that_cannot_write_keeps_the_entries_and_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let history = history(dir.path(), &[]);
        let a = history.record("http://a/", &By::Person).unwrap();
        // The temporary file's place is taken: the rewrite fails.
        std::fs::create_dir(dir.path().join("history.jsonl.tmp")).unwrap();
        assert!(history.delete(std::slice::from_ref(&a)).is_err());
        assert!(history.clear(None).is_err());
        assert_eq!(history.list(None, None).len(), 1);
        std::fs::remove_dir(dir.path().join("history.jsonl.tmp")).unwrap();
        history.delete(&[a]).unwrap();
        assert!(history.list(None, None).is_empty());
    }

    #[test]
    fn a_line_cut_short_is_dropped_before_the_next_append() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(FILE_NAME);
        let kept = format!(r#"{{"id":"ha","url":"http://a/","at":{}}}"#, unix_ms());
        std::fs::write(&file, format!("{kept}\n{{\"id\":\"hb\",\"url\":\"ht")).unwrap();
        history(dir.path(), &[])
            .record("http://c/", &By::Person)
            .unwrap();
        let urls: Vec<_> = history(dir.path(), &[])
            .list(None, None)
            .into_iter()
            .map(|e| e.url)
            .collect();
        assert_eq!(urls, ["http://c/", "http://a/"]);
    }

    #[test]
    fn title_changes_do_not_grow_the_file_without_bound() {
        let dir = tempfile::tempdir().unwrap();
        let history = history(dir.path(), &[]);
        let a = history.record("http://a/", &By::Person).unwrap();
        for n in 0..=2 * MAX_OBSOLETE_LINES {
            history.title(&a, "http://a/", &format!("tick {n}"));
        }
        let text = std::fs::read_to_string(dir.path().join(FILE_NAME)).unwrap();
        assert!(
            text.lines().count() <= MAX_OBSOLETE_LINES + 1,
            "{}",
            text.lines().count()
        );
        let title = format!("tick {}", 2 * MAX_OBSOLETE_LINES);
        assert_eq!(history.list(None, None)[0].title, title);
    }

    #[test]
    fn expired_visits_leave_memory_at_once_and_the_file_in_batches() {
        let dir = tempfile::tempdir().unwrap();
        let history = history(dir.path(), &[("history.retention", "1d")]);
        let old = unix_ms() - 2 * 24 * 3600 * 1000;
        history.record_at("http://old/", &By::Person, old).unwrap();
        history.record("http://new/", &By::Person).unwrap();
        let urls: Vec<_> = history
            .list(None, None)
            .into_iter()
            .map(|e| e.url)
            .collect();
        assert_eq!(urls, ["http://new/"]);
        let text = std::fs::read_to_string(dir.path().join(FILE_NAME)).unwrap();
        assert!(
            text.contains("http://old/"),
            "one expired line costs no rewrite"
        );
    }

    #[test]
    fn a_clear_removes_expired_lines_from_the_file_too() {
        let dir = tempfile::tempdir().unwrap();
        let history = history(dir.path(), &[("history.retention", "1d")]);
        let old = unix_ms() - 2 * 24 * 3600 * 1000;
        assert!(history.record_at("http://old/", &By::Person, old).is_some());
        assert!(history.list(None, None).is_empty());
        history.clear(None).unwrap();
        let text = std::fs::read_to_string(dir.path().join(FILE_NAME)).unwrap();
        assert!(!text.contains("http://old/"), "{text}");
    }

    #[test]
    fn a_visit_held_through_a_clear_is_not_stored() {
        let dir = tempfile::tempdir().unwrap();
        let (tabs, history) = tabs(dir.path());
        let agent_open = tabs.call(None, By::Agent("w1".into()));
        let person_open = tabs.call(None, By::Person);
        let opened = Event::TabOpened {
            tab: "t1".into(),
            identity: None,
        };
        tabs.event(&opened, false);
        commit(&tabs, "t1", "http://before-clear/", false);
        std::thread::sleep(Duration::from_millis(2));
        history.clear(None).unwrap();
        person_open.opened("t1");
        drop((agent_open, person_open));
        assert!(visits(&history).is_empty());
    }

    #[test]
    fn agent_entries_reserve_their_session_ids() {
        let dir = tempfile::tempdir().unwrap();
        let history = history(dir.path(), &[("history.record_agents", "on")]);
        assert_eq!(history.last_workspace(), 0);
        history.record("http://a/", &By::Agent("w7".into()));
        history.record("http://b/", &By::Agent("w3".into()));
        assert_eq!(history.last_workspace(), 7);
    }

    #[test]
    fn a_call_whose_navigation_settled_before_it_answered_claims_no_more() {
        let dir = tempfile::tempdir().unwrap();
        let (tabs, history) = tabs(dir.path());
        let host = tabs.call(Some("t1"), By::Person);
        commit(&tabs, "t1", "http://person/", false);
        settle(&tabs, "t1");
        drop(host);
        let agent_call = tabs.call(Some("t1"), By::Agent("w1".into()));
        commit(&tabs, "t1", "http://agent/", false);
        drop(agent_call);
        assert_eq!(
            visits(&history),
            [person("http://person/"), agent("http://agent/")]
        );
    }

    #[test]
    fn a_line_cut_inside_a_character_spoils_only_itself() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(FILE_NAME);
        let kept = format!(r#"{{"id":"ha","url":"http://a/","at":{}}}"#, unix_ms());
        let mut bytes =
            format!("{kept}\n{{\"id\":\"hb\",\"url\":\"http://b/\",\"title\":\"").into_bytes();
        bytes.extend_from_slice(&"é".as_bytes()[..1]);
        std::fs::write(&file, bytes).unwrap();
        let urls: Vec<_> = history(dir.path(), &[])
            .list(None, None)
            .into_iter()
            .map(|e| e.url)
            .collect();
        assert_eq!(urls, ["http://a/"]);
        assert!(std::fs::read_to_string(&file).is_ok(), "rewritten as UTF-8");
    }

    #[test]
    fn an_open_call_claims_its_tab_after_a_person_commit_in_between() {
        let dir = tempfile::tempdir().unwrap();
        let (tabs, history) = tabs(dir.path());
        let open = tabs.call(None, By::Agent("w1".into()));
        let opened = Event::TabOpened {
            tab: "t1".into(),
            identity: None,
        };
        tabs.event(&opened, false);
        commit(&tabs, "t1", "http://person/", true);
        commit(&tabs, "t1", "http://requested/", false);
        open.opened("t1");
        drop(open);
        assert_eq!(
            visits(&history),
            [person("http://person/"), agent("http://requested/")]
        );
    }

    #[test]
    fn a_person_commit_on_a_waiting_tab_leaves_the_held_visits_waiting() {
        let dir = tempfile::tempdir().unwrap();
        let (tabs, history) = tabs(dir.path());
        let agent_open = tabs.call(None, By::Agent("w1".into()));
        let person_open = tabs.call(None, By::Person);
        let opened = Event::TabOpened {
            tab: "t1".into(),
            identity: None,
        };
        tabs.event(&opened, false);
        commit(&tabs, "t1", "http://agent-opened/", false);
        std::thread::sleep(Duration::from_millis(2));
        commit(&tabs, "t1", "http://person-typed/", true);
        agent_open.opened("t1");
        drop((agent_open, person_open));
        // In visit order, the held one first; the tab stays the person's.
        settle(&tabs, "t1");
        std::thread::sleep(LINGER);
        commit(&tabs, "t1", "http://redirect/", false);
        assert_eq!(
            visits(&history),
            [
                agent("http://agent-opened/"),
                person("http://person-typed/"),
                person("http://redirect/"),
            ]
        );
    }

    #[test]
    fn concurrent_opens_by_different_callers_wait_for_the_answer() {
        let dir = tempfile::tempdir().unwrap();
        let (tabs, history) = tabs(dir.path());
        let agent_open = tabs.call(None, By::Agent("w1".into()));
        let person_open = tabs.call(None, By::Person);
        for tab in ["t1", "t2"] {
            let opened = Event::TabOpened {
                tab: tab.into(),
                identity: None,
            };
            tabs.event(&opened, false);
        }
        commit(&tabs, "t1", "http://agent-opened/", false);
        commit(&tabs, "t2", "http://person-opened/", false);
        assert!(visits(&history).is_empty(), "nothing before the answers");
        person_open.opened("t1");
        agent_open.opened("t2");
        drop((agent_open, person_open));
        assert_eq!(
            visits(&history),
            [
                person("http://agent-opened/"),
                agent("http://person-opened/")
            ]
        );
    }

    #[test]
    fn an_open_claims_the_tab_its_reply_names_not_the_one_announced_first() {
        let dir = tempfile::tempdir().unwrap();
        let (tabs, history) = tabs(dir.path());
        // Two opens by the person; the stream announces t1 for the first.
        let first = tabs.call(None, By::Person);
        let second = tabs.call(None, By::Person);
        for tab in ["t1", "t2"] {
            let opened = Event::TabOpened {
                tab: tab.into(),
                identity: None,
            };
            tabs.event(&opened, false);
        }
        // The first made t2, and its navigation settles.
        first.opened("t2");
        drop(first);
        commit(&tabs, "t2", "http://first-opened/", false);
        settle(&tabs, "t2");
        // The second open, still running, made t1: it claims nothing on t2.
        let agent_call = tabs.call(Some("t2"), By::Agent("w1".into()));
        commit(&tabs, "t2", "http://agent/", false);
        drop(agent_call);
        second.opened("t1");
        drop(second);
        assert_eq!(
            visits(&history),
            [person("http://first-opened/"), agent("http://agent/")]
        );
    }

    #[test]
    fn a_waiting_tab_that_closes_keeps_its_visits_for_its_open_call() {
        let dir = tempfile::tempdir().unwrap();
        let (tabs, history) = tabs(dir.path());
        let agent_open = tabs.call(None, By::Agent("w1".into()));
        let person_open = tabs.call(None, By::Person);
        let opened = Event::TabOpened {
            tab: "t1".into(),
            identity: None,
        };
        tabs.event(&opened, false);
        commit(&tabs, "t1", "http://agent-opened/", false);
        tabs.event(&Event::TabClosed { tab: "t1".into() }, false);
        assert!(visits(&history).is_empty(), "nothing before the answer");
        agent_open.opened("t1");
        drop((agent_open, person_open));
        assert_eq!(visits(&history), [agent("http://agent-opened/")]);

        // When no open names a closed tab, its visits go unstored.
        let agent_open = tabs.call(None, By::Agent("w1".into()));
        let person_open = tabs.call(None, By::Person);
        let opened = Event::TabOpened {
            tab: "t2".into(),
            identity: None,
        };
        tabs.event(&opened, false);
        commit(&tabs, "t2", "http://unnamed/", false);
        tabs.event(&Event::TabClosed { tab: "t2".into() }, false);
        drop((agent_open, person_open));
        std::thread::sleep(LINGER);
        settle(&tabs, "t3");
        assert_eq!(visits(&history), [agent("http://agent-opened/")]);
    }

    #[test]
    fn opens_that_trade_tabs_keep_what_each_tab_settled() {
        let dir = tempfile::tempdir().unwrap();
        let (tabs, history) = tabs(dir.path());
        let first = tabs.call(None, By::Person);
        let second = tabs.call(None, By::Person);
        for tab in ["t1", "t2"] {
            let opened = Event::TabOpened {
                tab: tab.into(),
                identity: None,
            };
            tabs.event(&opened, false);
            commit(&tabs, tab, &format!("http://{tab}-opened/"), false);
            settle(&tabs, tab);
        }
        // The replies name the tabs the other way round.
        first.opened("t2");
        second.opened("t1");
        drop((first, second));
        // Both navigations settled: neither call claims an agent's commit.
        let agent_call = tabs.call(Some("t1"), By::Agent("w1".into()));
        commit(&tabs, "t1", "http://agent/", false);
        drop(agent_call);
        assert_eq!(
            visits(&history),
            [
                person("http://t1-opened/"),
                person("http://t2-opened/"),
                agent("http://agent/"),
            ]
        );
    }

    #[test]
    fn a_closed_tab_flushed_late_leaves_the_latest_attribution() {
        let dir = tempfile::tempdir().unwrap();
        let (tabs, history) = tabs(dir.path());
        let agent_open = tabs.call(None, By::Agent("w1".into()));
        let person_open = tabs.call(None, By::Person);
        let opened = Event::TabOpened {
            tab: "t1".into(),
            identity: None,
        };
        tabs.event(&opened, false);
        commit(&tabs, "t1", "http://agent-opened/", false);
        std::thread::sleep(Duration::from_millis(2));
        commit(&tabs, "t1", "http://person-typed/", true);
        tabs.event(&Event::TabClosed { tab: "t1".into() }, false);
        agent_open.opened("t1");
        drop((agent_open, person_open));
        std::thread::sleep(LINGER);
        // A tab a page opened takes the workspace's latest: the person's.
        let popup = Event::TabOpened {
            tab: "t2".into(),
            identity: None,
        };
        tabs.event(&popup, false);
        commit(&tabs, "t2", "http://popup/", false);
        assert_eq!(
            visits(&history),
            [
                agent("http://agent-opened/"),
                person("http://person-typed/"),
                person("http://popup/"),
            ]
        );
    }

    #[test]
    fn titles_after_a_same_document_url_change_reach_the_entry() {
        let dir = tempfile::tempdir().unwrap();
        let (tabs, history) = tabs(dir.path());
        commit(&tabs, "t1", "http://app/", false);
        let moved = Event::UrlChanged {
            tab: "t1".into(),
            url: "http://app/inbox".into(),
        };
        tabs.event(&moved, false);
        title(&tabs, "t1", "http://app/inbox", "Inbox");
        assert_eq!(history.list(Some("inbox"), None).len(), 1, "title search");
        // A title for another document's URL is not this entry's.
        title(&tabs, "t1", "http://elsewhere/", "Elsewhere");
        let titles: Vec<_> = history
            .list(None, None)
            .into_iter()
            .map(|e| e.title)
            .collect();
        assert_eq!(titles, ["Inbox"]);
        // The next commit starts a document of its own.
        commit(&tabs, "t1", "http://next/", false);
        title(&tabs, "t1", "http://app/inbox", "Stale");
        let titles: Vec<_> = history
            .list(None, None)
            .into_iter()
            .map(|e| e.title)
            .collect();
        assert_eq!(titles, ["", "Inbox"]);
    }

    fn title(tabs: &Tabs, tab: &str, url: &str, text: &str) {
        let event = Event::TitleChanged {
            tab: tab.into(),
            title: clast_browser_protocol::Untrusted {
                origin: url.into(),
                nonce: "n".into(),
                text: text.into(),
            },
            url: url.into(),
        };
        tabs.event(&event, false);
    }

    #[test]
    fn a_cancelled_call_claims_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let (tabs, history) = tabs(dir.path());
        drop(tabs.call(Some("t1"), By::Person));
        commit(&tabs, "t1", "http://person/", false);
        settle(&tabs, "t1");
        // Refused before it reached the engine: the next commit inherits.
        tabs.call(Some("t1"), By::Agent("w1".into())).cancel();
        commit(&tabs, "t1", "http://redirect/", false);
        assert_eq!(
            visits(&history),
            [person("http://person/"), person("http://redirect/")]
        );
    }

    #[test]
    fn a_commit_under_app_control_names_the_grant() {
        let dir = tempfile::tempdir().unwrap();
        let (tabs, history) = tabs(dir.path());
        tabs.app_took_over("t1", "w1", "g1");
        tabs.event(&Event::TakenOver { tab: "t1".into() }, false);
        commit(&tabs, "t1", "http://fixture.test/driven", false);
        let visits = history.list(None, None);
        assert_eq!(visits.len(), 1);
        assert_eq!(visits[0].agent.as_deref(), Some("w1"));
        assert_eq!(visits[0].app_grant.as_deref(), Some("g1"));
        tabs.event(
            &Event::HandedBack {
                tab: "t1".into(),
                disconnected: true,
            },
            false,
        );
        let _call = tabs.call(Some("t1"), By::Agent("w1".into()));
        commit(&tabs, "t1", "http://fixture.test/agent", false);
        assert_eq!(history.list(None, None)[0].app_grant, None);
    }

    #[test]
    fn an_app_drive_keeps_its_commit_after_handing_back() {
        let dir = tempfile::tempdir().unwrap();
        let (tabs, history) = tabs(dir.path());
        drop(tabs.call(Some("t1"), By::Agent("w1".into())));
        commit(&tabs, "t1", "http://fixture.test/agent", false);
        settle(&tabs, "t1");
        tabs.app_took_over("t1", "w1", "g1");
        tabs.event(&Event::TakenOver { tab: "t1".into() }, false);
        let drive = tabs.call(
            Some("t1"),
            By::App {
                workspace: "w1".into(),
                grant: "g1".into(),
            },
        );
        tabs.event(
            &Event::HandedBack {
                tab: "t1".into(),
                disconnected: false,
            },
            false,
        );
        drop(drive);
        commit(&tabs, "t1", "http://fixture.test/driven", false);
        assert_eq!(history.list(None, None)[0].app_grant.as_deref(), Some("g1"));
    }

    fn tabs(dir: &Path) -> (Arc<Tabs>, Arc<History>) {
        let history = history(dir, &[("history.record_agents", "on")]);
        let tabs = Arc::new(Tabs::default());
        tabs.start(history.clone(), "w1".into());
        (tabs, history)
    }

    fn commit(tabs: &Tabs, tab: &str, url: &str, person: bool) {
        let event = Event::NavigationCommitted {
            tab: tab.into(),
            url: url.into(),
        };
        tabs.event(&event, person);
    }

    fn settle(tabs: &Tabs, tab: &str) {
        let event = Event::LoadState {
            tab: tab.into(),
            state: LoadState::Complete,
        };
        tabs.event(&event, false);
    }

    /// Each URL with its agent, oldest first.
    fn visits(history: &History) -> Vec<(String, Option<String>)> {
        let mut list = history.list(None, None);
        list.reverse();
        list.into_iter().map(|e| (e.url, e.agent)).collect()
    }

    fn agent(url: &str) -> (String, Option<String>) {
        (url.into(), Some("w1".into()))
    }

    fn person(url: &str) -> (String, Option<String>) {
        (url.into(), None)
    }

    #[test]
    fn the_person_wins_over_a_running_agent_call() {
        let dir = tempfile::tempdir().unwrap();
        let (tabs, history) = tabs(dir.path());
        let agent_call = tabs.call(Some("t1"), By::Agent("w1".into()));
        commit(&tabs, "t1", "http://host-started/", true);
        tabs.event(&Event::TakenOver { tab: "t1".into() }, false);
        commit(&tabs, "t1", "http://held/", false);
        let back = Event::HandedBack {
            tab: "t1".into(),
            disconnected: false,
        };
        tabs.event(&back, false);
        commit(&tabs, "t1", "http://agent/", false);
        let host_call = tabs.call(Some("t1"), By::Person);
        commit(&tabs, "t1", "http://both-running/", false);
        drop((agent_call, host_call));
        assert_eq!(
            visits(&history),
            [
                person("http://host-started/"),
                person("http://held/"),
                agent("http://agent/"),
                person("http://both-running/"),
            ]
        );
    }

    #[test]
    fn other_commits_inherit_and_a_call_lingers_until_its_navigation_settles() {
        let dir = tempfile::tempdir().unwrap();
        let (tabs, history) = tabs(dir.path());
        // An agent's open: the new tab is the agent's.
        let open = tabs.call(None, By::Agent("w1".into()));
        let opened = Event::TabOpened {
            tab: "t1".into(),
            identity: None,
        };
        tabs.event(&opened, false);
        drop(open);
        commit(&tabs, "t1", "http://opened/", false);
        // The person's call, then a redirect after it settled: the person's.
        drop(tabs.call(Some("t1"), By::Person));
        commit(&tabs, "t1", "http://person/", false);
        settle(&tabs, "t1");
        commit(&tabs, "t1", "http://redirect/", false);
        // An agent call answered before its commit arrived: still the agent's.
        drop(tabs.call(Some("t1"), By::Agent("w1".into())));
        commit(&tabs, "t1", "http://late/", false);
        settle(&tabs, "t1");
        // A tab a page opened, with no call running: the last commit's.
        let popup = Event::TabOpened {
            tab: "t2".into(),
            identity: None,
        };
        tabs.event(&popup, false);
        commit(&tabs, "t2", "http://popup/", false);
        assert_eq!(
            visits(&history),
            [
                agent("http://opened/"),
                person("http://person/"),
                person("http://redirect/"),
                agent("http://late/"),
                agent("http://popup/"),
            ]
        );
    }

    #[test]
    fn agents_are_kept_only_when_recorded() {
        let dir = tempfile::tempdir().unwrap();
        let agent = By::Agent("w1".into());
        assert!(
            history(dir.path(), &[])
                .record("http://a/", &agent)
                .is_none()
        );
        let on = history(dir.path(), &[("history.record_agents", "on")]);
        on.record("http://a/", &agent).unwrap();
        assert_eq!(on.list(None, None)[0].agent.as_deref(), Some("w1"));
    }
}
