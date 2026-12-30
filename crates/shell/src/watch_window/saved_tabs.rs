//! The list of the person's own tabs on disk, for the next start of the app
//! or of the service. Only the addresses and titles are kept: a page loads
//! again once its tab is on show.

use std::collections::{HashMap, HashSet};
use std::fs::OpenOptions;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use clast_browser_os::files::{Private as _, check_private};
use clast_browser_sdk::Tab;
use serde_json::{Value, json};
use tokio::time::Instant;

use super::browser_window::MAX_TITLE;
use super::headings::Headings;
use crate::Frame;

const FILE: &str = "your-tabs.json";
/// The service cuts a longer address, and a part of one leads elsewhere.
const MAX_URL: usize = 8 * 1024;
pub(super) const BLANK: &str = "about:blank";
/// No tab of a service has such an id.
const SAVED: &str = "saved-";

/// How long a change waits for others before it is written.
const SETTLED: Duration = Duration::from_secs(1);
/// How long a tab that closed without the person's word stays in the file. A
/// browser that is told to end closes its tabs first, and they are to come
/// back.
const GONE: Duration = Duration::from_secs(5);
/// When a write that failed is tried again.
const AGAIN: Duration = Duration::from_secs(5);

#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct SavedTab {
    /// One of its own for each tab of each workspace, so that a list read
    /// earlier never means another tab.
    pub id: String,
    pub url: String,
    pub title: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct SavedTabs {
    pub tabs: Vec<SavedTab>,
    /// Where the one on show is in `tabs`.
    pub shown: usize,
}

/// Whether `tab` is one of a list on disk.
pub(super) fn is_saved(tab: &Tab) -> bool {
    tab.0.starts_with(SAVED)
}

impl SavedTabs {
    /// None without a file, or with one that is no list. An error is one that
    /// may have tabs, so nobody writes over it.
    pub fn read(dir: &Path) -> io::Result<Self> {
        let text = match std::fs::read(dir.join(FILE)) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            text => text?,
        };
        let read = || {
            let saved: Value = serde_json::from_slice(&text).ok()?;
            let text = |tab: &Value, name| Some(tab.get(name)?.as_str()?.to_owned());
            let tabs = saved.get("tabs")?.as_array()?.iter().filter_map(|tab| {
                Some(SavedTab {
                    id: text(tab, "id").filter(|id| id.starts_with(SAVED))?,
                    url: text(tab, "url")?,
                    title: text(tab, "title").unwrap_or_default(),
                })
            });
            let shown = saved.get("shown").and_then(Value::as_u64).unwrap_or(0);
            Some(Self {
                tabs: tabs.collect(),
                shown: shown as usize,
            })
        };
        let mut saved = read().unwrap_or_default();
        saved.shown = saved.shown.min(saved.tabs.len().saturating_sub(1));
        Ok(saved)
    }

    /// Only this user can open the file.
    pub fn write(&self, dir: &Path) -> io::Result<()> {
        let tabs = self.tabs.iter();
        let tabs = tabs.map(|tab| json!({ "id": tab.id, "url": tab.url, "title": tab.title }));
        let text = json!({ "tabs": tabs.collect::<Vec<_>>(), "shown": self.shown });
        let path = dir.join(FILE);
        let temporary = path.with_extension("json.tmp");
        // One that a crash left could have been opened up since.
        std::fs::remove_file(&temporary).ok();
        let mut options = OpenOptions::new();
        let mut file = (options.write(true).create_new(true).private()).open(&temporary)?;
        let written = check_private(&file)
            .and_then(|()| file.write_all(text.to_string().as_bytes()))
            .and_then(|()| file.sync_all())
            .and_then(|()| std::fs::rename(&temporary, &path));
        if written.is_err() {
            std::fs::remove_file(&temporary).ok();
        }
        written
    }

    pub fn remove(&mut self, id: &str) {
        if let Some(at) = self.tabs.iter().position(|tab| tab.id == id) {
            self.tabs.remove(at);
            self.shown -= usize::from(self.shown > at);
            self.shown = self.shown.min(self.tabs.len().saturating_sub(1));
        }
    }

    /// Puts `tab` where it was. The one on show stays.
    fn insert(&mut self, at: usize, tab: &SavedTab) {
        let at = at.min(self.tabs.len());
        self.shown += usize::from(!self.tabs.is_empty() && at <= self.shown);
        self.tabs.insert(at, tab.clone());
    }

    /// The tabs in `frame` that have a page to come back to, or are on their
    /// way to one, without those in `closed`.
    fn of(workspace: u64, frame: &Frame, headings: &Headings, closed: &HashSet<String>) -> Self {
        let shown = frame.active().map(|row| &row.tab);
        let mut saved = Self::default();
        for row in frame.tabs() {
            let next = headings.next(row).filter(|url| url.len() <= MAX_URL);
            let url = next.unwrap_or(&row.url);
            let kept = !matches!(url, "" | BLANK) && url.len() <= MAX_URL;
            if kept && !closed.contains(&row.tab.0) {
                saved.tabs.push(SavedTab {
                    id: id_of(workspace, &row.tab.0),
                    url: url.to_owned(),
                    title: match row.navigation_error {
                        None if url == row.url => row.title.chars().take(MAX_TITLE).collect(),
                        _ => String::new(),
                    },
                });
            }
            // Without a page of its own, the one before it.
            if Some(&row.tab) == shown {
                saved.shown = saved.tabs.len().saturating_sub(1);
            }
        }
        saved
    }
}

fn id_of(workspace: u64, tab: &str) -> String {
    format!("{SAVED}{workspace}-{tab}")
}

/// Writes the list as the tabs change.
pub(super) struct Saver {
    /// `None` keeps nothing.
    dir: Option<PathBuf>,
    /// When the workspace was made.
    workspace: u64,
    written: SavedTabs,
    next: SavedTabs,
    due: Option<Instant>,
    /// The tabs that opened for those of the last list, by the latter.
    reopened: HashMap<Tab, Tab>,
    /// Tabs the person closed, by id, which the list of the service has for a
    /// moment longer.
    closed: HashSet<String>,
    /// Tabs that closed on their own just now, with their place.
    held: Vec<(usize, SavedTab)>,
    /// The one of them that was on show before the first of them closed.
    held_shown: Option<String>,
    /// When to ask whether the browser that closed them still runs, by the
    /// last of them, or without one when they go.
    ask: Option<(Instant, Option<Tab>)>,
    failed: bool,
    /// Why writes fail since the last one, or that they work again.
    news: Option<Option<String>>,
}

impl Saver {
    /// `written` is what the file has.
    pub fn new(dir: Option<&Path>, workspace: u64, written: SavedTabs) -> Self {
        Self {
            dir: dir.map(Path::to_owned),
            workspace,
            next: written.clone(),
            written,
            due: None,
            reopened: HashMap::new(),
            closed: HashSet::new(),
            held: Vec::new(),
            held_shown: None,
            ask: None,
            failed: false,
            news: None,
        }
    }

    pub fn note(&mut self, frame: &Frame, headings: &Headings) {
        // The browser ended, and its tabs come back.
        if frame.browser_exit_message().is_some() {
            return;
        }
        self.next = SavedTabs::of(self.workspace, frame, headings, &self.closed);
        for (at, tab) in &self.held {
            self.next.insert(*at, tab);
        }
        let shown = self.held_shown.as_ref();
        let shown = shown.and_then(|id| self.held.iter().find(|(_, tab)| tab.id == *id));
        if let Some((at, _)) = shown {
            self.next.shown = *at;
        }
        if self.next == self.written {
            self.due = None;
        } else {
            self.due.get_or_insert_with(|| Instant::now() + SETTLED);
        }
    }

    /// The person closes `tab`: it does not come back, whatever happens next.
    pub fn close(&mut self, tab: &Tab, frame: &Frame, headings: &Headings) {
        self.closes(tab);
        self.note(frame, headings);
        self.write();
    }

    /// The same for one that the file does not have.
    pub fn closes(&mut self, tab: &Tab) {
        self.closed.insert(tab.0.clone());
    }

    /// The tabs of the last list are open, as these.
    pub fn reopens(&mut self, tabs: HashMap<Tab, Tab>) {
        self.reopened = tabs;
    }

    /// `tab` stays open after all.
    pub fn stays(&mut self, tab: &Tab) {
        self.closed.remove(&tab.0);
    }

    /// The person closes a tab that is not open yet, or no longer: one of the
    /// list on disk or of the service.
    pub fn forget(&mut self, tab: &Tab) {
        // The list has the one or the other, by whether it was noted since.
        self.next.remove(&tab.0);
        let new = self.reopened.get(tab).unwrap_or(tab);
        self.next.remove(&id_of(self.workspace, &new.0));
        self.write();
    }

    /// The person sent `tab` to `url`, and there is no list of the service any
    /// more.
    pub fn goes(&mut self, tab: &Tab, url: String) {
        if url == BLANK || url.len() > MAX_URL {
            return;
        }
        let id = id_of(self.workspace, &tab.0);
        let tabs = &mut self.next.tabs;
        match tabs.iter_mut().find(|tab| tab.id == id) {
            Some(tab) if tab.url == url => {}
            Some(tab) => (tab.url, tab.title) = (url, String::new()),
            // It was blank.
            None => tabs.push(SavedTab {
                id,
                url,
                title: String::new(),
            }),
        }
        self.write();
    }

    /// `tab` left the list of the service. Comes before the [`Self::note`]
    /// without it.
    pub fn left(&mut self, tab: &str) {
        if self.closed.remove(tab) {
            return;
        }
        let id = id_of(self.workspace, tab);
        if let Some(at) = self.next.tabs.iter().position(|saved| saved.id == id) {
            if self.held.is_empty() {
                let shown = self.next.tabs.get(self.next.shown);
                self.held_shown = shown.map(|tab| tab.id.clone());
            }
            self.held.push((at, self.next.tabs[at].clone()));
            self.held.sort_by_key(|(at, _)| *at);
            self.ask = Some((Instant::now() + GONE, Some(Tab(tab.to_owned()))));
        }
    }

    /// Whether the file has tabs, for a browser that ended.
    pub fn has_tabs(&self) -> bool {
        !self.written.tabs.is_empty()
    }

    /// Waits until there is something to do for [`Self::tick`].
    pub async fn due(&self) {
        let ask = self.ask.as_ref().map(|(at, _)| *at);
        match self.due.into_iter().chain(ask).min() {
            Some(due) => tokio::time::sleep_until(due).await,
            None => std::future::pending().await,
        }
    }

    /// Writes what is due. The tab it answers with closed on its own: whether
    /// the browser still runs is to be found out within [`SETTLED`].
    pub fn tick(&mut self) -> Option<Tab> {
        let now = Instant::now();
        if self.due.is_some_and(|due| due <= now) {
            self.write();
        }
        let (_, tab) = self.ask.take_if(|(at, _)| *at <= now)?;
        match tab {
            Some(_) => self.ask = Some((now + SETTLED, None)),
            None => self.held.clear(),
        }
        tab
    }

    pub fn write(&mut self) {
        self.due = None;
        let Some(dir) = self.dir.as_ref().filter(|_| self.next != self.written) else {
            return;
        };
        match self.next.write(dir) {
            Ok(()) => {
                self.written.clone_from(&self.next);
                if std::mem::take(&mut self.failed) {
                    self.news = Some(None);
                }
            }
            Err(error) => {
                let why = unsaved(&error);
                eprintln!("{why}");
                if !std::mem::replace(&mut self.failed, true) {
                    self.news = Some(Some(why));
                }
                self.due = Some(Instant::now() + AGAIN);
            }
        }
    }

    /// Why the list cannot be saved, or that it can again, once.
    pub fn take_news(&mut self) -> Option<Option<String>> {
        self.news.take()
    }
}

pub(super) fn unread(error: &io::Error) -> String {
    format!("Could not read the list of your tabs: {error}")
}

pub(super) fn unsaved(error: &io::Error) -> String {
    format!("Could not save the list of your tabs: {error}")
}

#[cfg(test)]
mod tests {
    use clast_browser_sdk::Event;

    use super::*;

    fn frame(urls: &[&str]) -> Frame {
        let mut frame = Frame::default();
        for (at, url) in urls.iter().enumerate() {
            let tab = format!("t{at}");
            frame.opened(Tab(tab.clone()));
            let url = (*url).to_owned();
            frame.apply(&Event::UrlChanged { tab, url });
        }
        frame
    }

    fn urls(saved: &SavedTabs) -> Vec<&str> {
        saved.tabs.iter().map(|tab| tab.url.as_str()).collect()
    }

    #[test]
    fn the_file_is_the_persons_alone_and_a_broken_one_has_no_tabs() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(SavedTabs::read(dir.path()).unwrap(), SavedTabs::default());
        let tab = |url: &str| SavedTab {
            id: format!("saved-1-{url}"),
            url: url.into(),
            title: "Ünï \"code\"".into(),
        };
        let saved = SavedTabs {
            tabs: vec![tab("https://a.test/?q=1"), tab("https://b.test/")],
            shown: 1,
        };
        for _ in 0..2 {
            saved.write(dir.path()).unwrap();
            assert_eq!(SavedTabs::read(dir.path()).unwrap(), saved);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let file = dir.path().join(FILE).metadata().unwrap();
            assert_eq!(file.permissions().mode() & 0o777, 0o600);
        }
        for (text, tabs, shown) in [
            ("", 0, 0),
            ("[]", 0, 0),
            (
                r#"{"tabs": [{"id": "saved-1", "url": 1}, {"url": "a"}]}"#,
                0,
                0,
            ),
            (r#"{"tabs": [{"id": "t1", "url": "a"}], "shown": 7}"#, 0, 0),
            (
                r#"{"tabs": [{"id": "saved-1", "url": "a"}], "shown": 7}"#,
                1,
                0,
            ),
        ] {
            std::fs::write(dir.path().join(FILE), text).unwrap();
            let read = SavedTabs::read(dir.path()).unwrap();
            assert_eq!((read.tabs.len(), read.shown), (tabs, shown), "{text}");
        }
    }

    #[test]
    fn a_tab_without_a_page_is_not_kept() {
        let mut open = frame(&["https://a.test/", BLANK, "https://c.test/", BLANK]);
        let headings = Headings::of(&[("t3", "https://d.test/")]);
        let none = HashSet::new();
        let saved = SavedTabs::of(1, &open, &headings, &none);
        assert_eq!(urls(&saved), ["https://a.test/", "https://c.test/"]);
        let long = format!("https://a.test/?{}", "q".repeat(MAX_URL));
        let cut = SavedTabs::of(1, &frame(&[&long]), &headings, &none);
        assert_eq!(cut, SavedTabs::default(), "the service cuts it");
        // One on its way has where it goes.
        let (tab, url) = ("t3".to_owned(), "https://d.test/".to_owned());
        open.apply(&Event::NavigationStarted { tab, url });
        let saved = SavedTabs::of(1, &open, &headings, &none);
        assert_eq!(urls(&saved)[2], "https://d.test/");
        for (shown, kept) in [("t0", 0), ("t1", 0), ("t2", 1), ("t3", 2)] {
            assert!(open.tabs.select(&Tab(shown.into())));
            let saved = SavedTabs::of(1, &open, &headings, &none);
            assert_eq!(saved.shown, kept, "{shown}");
        }
    }

    #[test]
    fn a_list_that_cannot_be_read_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(FILE)).unwrap();
        SavedTabs::read(dir.path()).unwrap_err();
    }

    #[test]
    fn a_close_counts_by_the_old_id_after_the_new_list_was_noted() {
        let dir = tempfile::tempdir().unwrap();
        let (mut saver, _) = three(dir.path());
        let old = Tab("saved-0-t9".into());
        saver.reopens(HashMap::from([(old.clone(), Tab("t1".into()))]));
        saver.forget(&old);
        saver.forget(&Tab("t2".into()));
        let left = SavedTabs::read(dir.path()).unwrap();
        assert_eq!(urls(&left), ["https://a.test/"]);
    }

    /// Three tabs that are on disk.
    fn three(dir: &Path) -> (Saver, Frame) {
        let open = frame(&["https://a.test/", "https://b.test/", "https://c.test/"]);
        let mut saver = Saver::new(Some(dir), 1, SavedTabs::default());
        saver.note(&open, &Headings::default());
        assert!(saver.due.is_some() && !saver.has_tabs());
        saver.write();
        assert_eq!(SavedTabs::read(dir).unwrap().tabs.len(), 3);
        (saver, open)
    }

    fn leaves(saver: &mut Saver, open: &mut Frame, tab: &str) {
        saver.left(tab);
        open.apply(&Event::TabClosed { tab: tab.into() });
        saver.note(open, &Headings::default());
    }

    #[test]
    fn a_tab_the_person_closed_goes_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let on_disk = || SavedTabs::read(dir.path()).unwrap().tabs.len();
        let (mut saver, mut open) = three(dir.path());
        let headings = Headings::default();
        saver.close(&Tab("t0".into()), &open, &headings);
        assert_eq!(on_disk(), 2, "before the service's list follows");
        // The service refused it.
        saver.stays(&Tab("t0".into()));
        saver.note(&open, &headings);
        saver.write();
        assert_eq!(on_disk(), 3);
        saver.close(&Tab("t0".into()), &open, &headings);
        leaves(&mut saver, &mut open, "t0");
        assert!(saver.due.is_none() && saver.ask.is_none());
        assert_eq!(on_disk(), 2);
    }

    #[test]
    fn a_tab_that_closed_on_its_own_stays_until_the_browser_is_known_to_run() {
        let dir = tempfile::tempdir().unwrap();
        let on_disk = || SavedTabs::read(dir.path()).unwrap();
        let (mut saver, mut open) = three(dir.path());
        assert!(open.tabs.select(&Tab("t2".into())));
        saver.note(&open, &Headings::default());
        for tab in ["t1", "t0"] {
            leaves(&mut saver, &mut open, tab);
            assert_eq!(saver.next.shown, 2);
        }
        // What else changed does not wait for it.
        let (tab, url) = ("t2".to_owned(), "https://d.test/".to_owned());
        open.apply(&Event::UrlChanged { tab, url });
        saver.note(&open, &Headings::default());
        saver.write();
        let list = ["https://a.test/", "https://b.test/", "https://d.test/"];
        assert_eq!((urls(&on_disk()), on_disk().shown), (list.to_vec(), 2));

        let passes = |saver: &mut Saver| {
            let (at, _) = saver.ask.as_mut().unwrap();
            assert!(*at > Instant::now());
            *at = Instant::now();
            saver.tick()
        };
        assert_eq!(passes(&mut saver), Some(Tab("t0".into())));
        assert_eq!(passes(&mut saver), None);
        saver.note(&open, &Headings::default());
        saver.write();
        assert_eq!((urls(&on_disk()), on_disk().shown), (vec![list[2]], 0));

        leaves(&mut saver, &mut open, "t2");
        open.apply(&Event::BrowserExited { crashed: true });
        saver.note(&open, &Headings::default());
        saver.write();
        assert!(saver.has_tabs());
        assert_eq!(on_disk().tabs.len(), 1, "the browser ended meanwhile");
    }

    #[test]
    fn the_tab_on_show_is_known_after_a_browser_closed_them_all() {
        let dir = tempfile::tempdir().unwrap();
        for order in [["t0", "t1", "t2"], ["t2", "t1", "t0"], ["t1", "t2", "t0"]] {
            let (mut saver, mut open) = three(dir.path());
            assert!(open.tabs.select(&Tab("t1".into())));
            saver.note(&open, &Headings::default());
            for tab in order {
                leaves(&mut saver, &mut open, tab);
            }
            saver.write();
            let saved = SavedTabs::read(dir.path()).unwrap();
            assert_eq!((saved.tabs.len(), saved.shown), (3, 1), "{order:?}");
        }
    }

    #[test]
    fn a_write_that_failed_is_said_once_and_tried_again() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let open = frame(&["https://a.test/"]);
        let mut saver = Saver::new(Some(&state), 1, SavedTabs::default());
        saver.note(&open, &Headings::default());
        for first in [true, false] {
            saver.write();
            assert_eq!(saver.take_news().is_some(), first);
            assert!(saver.due.is_some());
        }
        std::fs::create_dir(&state).unwrap();
        saver.due = Some(Instant::now());
        assert_eq!(saver.tick(), None);
        assert_eq!(SavedTabs::read(&state).unwrap().tabs.len(), 1);
        assert!(saver.due.is_none());
        assert_eq!(saver.take_news(), Some(None), "it works again");
    }
}
