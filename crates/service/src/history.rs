//! Browsing history (#97): each top-level document a tab commits, kept in
//! the state directory and attributed to the person or to a session's
//! agent. Only the owner token lists, searches, deletes or clears it, and
//! it is never exposed over MCP.
//!
//! Attribution, per commit, first match wins:
//! 1. The person's: the host reports it started the navigation, the person
//!    holds the tab ([`Event::TakenOver`]), or a call from the person's app
//!    on that tab is running.
//! 2. An agent's: that agent's call on the tab is running. A call counts
//!    from its request until its tab's navigation settles after the reply,
//!    or [`LINGER`] after the reply, since an engine may report the commit
//!    a little after answering.
//! 3. Otherwise the tab's previous commit's. A new tab is its creator's
//!    when a call opened it. Engines name no opener for a tab a page
//!    opened, so such a tab takes the attribution of a call running in the
//!    workspace, else of the workspace's last commit.
//!
//! With `history.record_agents = "off"`, agent commits are not stored; they
//! still count for rule 3.

use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::fs::OpenOptionsExt;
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
}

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
        match load(&history.path) {
            Ok(entries) => *lock(&history.entries) = entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => eprintln!("clast-browserd: cannot read the history: {e}"),
        }
        let mut entries = lock(&history.entries);
        if history.prune(&mut entries) {
            history.rewrite(&entries);
        }
        drop(entries);
        history
    }

    /// Stores a visit of `url`, unless it is an agent's and agents are not
    /// recorded, or a blank page. Answers the new entry's id.
    fn record(&self, url: &str, by: &By) -> Option<String> {
        let agent = match by {
            By::Person => None,
            By::Agent(_) if !self.record_agents => return None,
            By::Agent(session) => Some(session.clone()),
        };
        if url.starts_with("about:") {
            return None;
        }
        let mut entries = lock(&self.entries);
        let entry = HistoryEntry {
            // Random, so no id names another entry after a delete.
            id: format!("h{}", &crate::random_hex()[..16]),
            url: url.to_owned(),
            title: String::new(),
            at: unix_ms(),
            agent,
        };
        let id = entry.id.clone();
        self.append(&Line::Visit(entry.clone()));
        entries.list.push(entry);
        if self.prune(&mut entries) {
            self.rewrite(&entries);
        }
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
    }

    /// Newest first; with `text`, the entries whose URL or title holds it.
    pub(crate) fn list(&self, text: Option<&str>, limit: Option<usize>) -> Vec<HistoryEntry> {
        let mut entries = lock(&self.entries);
        if self.prune(&mut entries) {
            self.rewrite(&entries);
        }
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

    pub(crate) fn delete(&self, ids: &[String]) {
        self.remove(|e| ids.contains(&e.id));
    }

    /// Removes every entry, or those visited at or after `since`.
    pub(crate) fn clear(&self, since: Option<u64>) {
        self.remove(|e| since.is_none_or(|since| e.at >= since));
    }

    fn remove(&self, gone: impl Fn(&HistoryEntry) -> bool) {
        let mut entries = lock(&self.entries);
        let before = entries.list.len();
        entries.list.retain(|e| !gone(e));
        if entries.list.len() != before {
            self.rewrite(&entries);
        }
    }

    /// Drops entries older than the retention; whether any went.
    fn prune(&self, entries: &mut Entries) -> bool {
        let Some(retention) = self.retention else {
            return false;
        };
        let oldest = unix_ms().saturating_sub(retention.as_millis() as u64);
        let before = entries.list.len();
        entries.list.retain(|e| e.at >= oldest);
        entries.list.len() != before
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

    /// Replaces the file with `entries` alone, through a temporary file so
    /// a crash keeps the old or the new one whole.
    fn rewrite(&self, entries: &Entries) {
        let temporary = self.path.with_extension("jsonl.tmp");
        let written = open(&temporary, false).and_then(|mut file| {
            for entry in &entries.list {
                let mut text = serde_json::to_vec(&Line::Visit(entry.clone()))?;
                text.push(b'\n');
                file.write_all(&text)?;
            }
            file.sync_all()?;
            std::fs::rename(&temporary, &self.path)
        });
        if let Err(e) = written {
            eprintln!("clast-browserd: cannot write the history: {e}");
        }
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
        .mode(0o600)
        .open(path)
}

fn load(path: &Path) -> io::Result<Entries> {
    let mut entries = Entries::default();
    for line in BufReader::new(File::open(path)?).lines() {
        // A line cut short by a crash is skipped, not fatal.
        match serde_json::from_str(&line?) {
            Ok(Line::Visit(entry)) => entries.list.push(entry),
            Ok(Line::Title { title_of, title }) => {
                if let Some(e) = entries.list.iter_mut().rev().find(|e| e.id == title_of) {
                    e.title = title;
                }
            }
            Err(_) => {}
        }
    }
    Ok(entries)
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
    /// Tabs a person holds.
    held: HashSet<String>,
    /// Each tab's last stored entry, for the title its page reports.
    entry: HashMap<String, String>,
    calls: Vec<Call>,
    next_call: u64,
}

struct Call {
    id: u64,
    /// `None` for a call that names no tab, such as an open.
    tab: Option<String>,
    by: By,
    /// When it answered.
    ended: Option<Instant>,
}

impl Call {
    fn live(&self, now: Instant) -> bool {
        self.ended.is_none_or(|t| now.duration_since(t) < LINGER)
    }
}

/// A running call; dropping it starts its [`LINGER`].
pub(crate) struct Running {
    tabs: Arc<Tabs>,
    id: u64,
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
    }

    /// Takes in one event of the workspace's stream. `person`: the host
    /// said the person started this commit.
    pub(crate) fn event(&self, event: &Event, person: bool) {
        let Some((history, session)) = self.recorder.get() else {
            return;
        };
        let mut state = lock(&self.state);
        let now = Instant::now();
        match event {
            Event::TabOpened { tab, .. } => {
                let by = state.opened_by(now, session);
                state.by.insert(tab.clone(), by);
            }
            Event::NavigationCommitted { tab, url } => {
                let by = state.commit_by(tab, person, now, session);
                match history.record(url, &by) {
                    Some(id) => state.entry.insert(tab.clone(), id),
                    None => state.entry.remove(tab),
                };
                state.by.insert(tab.clone(), by.clone());
                state.last = Some(by);
            }
            Event::TitleChanged { tab, title, url } => {
                if let Some(id) = state.entry.get(tab) {
                    history.title(id, url, &title.text);
                }
            }
            Event::LoadState {
                tab,
                state: LoadState::Complete,
            }
            | Event::NavigationFailed { tab, .. } => {
                // Its navigation settled: ended calls stop claiming it.
                state
                    .calls
                    .retain(|c| c.ended.is_none() || c.tab.as_ref() != Some(tab));
            }
            Event::TakenOver { tab } => {
                state.held.insert(tab.clone());
            }
            Event::HandedBack { tab, .. } => {
                state.held.remove(tab);
            }
            Event::TabClosed { tab } => {
                state.by.remove(tab);
                state.held.remove(tab);
                state.entry.remove(tab);
            }
            _ => {}
        }
    }
}

impl State {
    /// Rules 1 to 3 for a commit on `tab`.
    fn commit_by(&self, tab: &str, person: bool, now: Instant, session: &str) -> By {
        if person || self.held.contains(tab) {
            return By::Person;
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

    /// A new tab: the call that opened it, which it uses up, else
    /// [`State::fallback`].
    fn opened_by(&mut self, now: Instant, session: &str) -> By {
        let opener = self
            .calls
            .iter()
            .rposition(|c| c.tab.is_none() && c.live(now));
        match opener {
            Some(i) => self.calls.remove(i).by,
            None => self.fallback(now, session),
        }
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
        first.delete(&[b]);
        assert!(first.record("about:blank", &By::Person).is_none());

        let again = history(dir.path(), &[]);
        let listed = again.list(None, None);
        assert_eq!(listed.len(), 1, "{listed:?}");
        assert_eq!(
            (listed[0].url.as_str(), listed[0].title.as_str()),
            ("http://a/", "A")
        );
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
