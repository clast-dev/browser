//! The list of the person's own tabs on disk, for the next start of the app
//! or of the service. Only the addresses and titles are kept: a page loads
//! again once its tab is on show.

use std::collections::{HashMap, HashSet};
use std::fs::OpenOptions;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use clast_browser_os::files::Private as _;
use clast_browser_sdk::Tab;
use serde_json::{Value, json};
use tokio::time::Instant;

use super::browser_window::MAX_TITLE;
use crate::Frame;

const FILE: &str = "your-tabs.json";
/// An address can be a whole page (`data:`).
const MAX_URL: usize = 64 * 1024;
const BLANK: &str = "about:blank";

/// How long a change waits for others before it is written.
const SETTLED: Duration = Duration::from_secs(1);
/// The same for a tab that closed without the person's word. A browser that is
/// told to end closes its tabs first, and those are to come back.
const GONE: Duration = Duration::from_secs(5);

#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct SavedTab {
    pub url: String,
    pub title: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct SavedTabs {
    pub tabs: Vec<SavedTab>,
    /// Where the one on show is in `tabs`.
    pub shown: usize,
}

impl SavedTabs {
    /// None for a file that is missing or not readable as one.
    pub fn read(dir: &Path) -> Self {
        let read = || {
            let text = std::fs::read(dir.join(FILE)).ok()?;
            let saved: Value = serde_json::from_slice(&text).ok()?;
            let text = |tab: &Value, name| Some(tab.get(name)?.as_str()?.to_owned());
            let tabs = saved.get("tabs")?.as_array()?.iter().filter_map(|tab| {
                Some(SavedTab {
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
        saved
    }

    /// Only this user can open the file.
    pub fn write(&self, dir: &Path) -> io::Result<()> {
        let tabs = self.tabs.iter();
        let tabs = tabs.map(|tab| json!({ "url": tab.url, "title": tab.title }));
        let text = json!({ "tabs": tabs.collect::<Vec<_>>(), "shown": self.shown });
        let path = dir.join(FILE);
        let temporary = path.with_extension("json.tmp");
        // One that a crash left could have been opened up since.
        std::fs::remove_file(&temporary).ok();
        let mut options = OpenOptions::new();
        let mut file = (options.write(true).create_new(true).private()).open(&temporary)?;
        file.write_all(text.to_string().as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&temporary, &path)
    }

    /// The tabs in `frame` that have a page to come back to, without those in
    /// `closed`. `started` says where each tab last set out for.
    fn of(frame: &Frame, started: &HashMap<String, String>, closed: &HashSet<String>) -> Self {
        let shown = frame.active().map(|row| &row.tab);
        let mut saved = Self::default();
        for row in frame.tabs() {
            let url = match row.url.as_str() {
                // The first page of a tab that is still on its way.
                BLANK if row.loading => started.get(&row.tab.0).map_or("", String::as_str),
                url => url,
            };
            let kept = !matches!(url, "" | BLANK) && url.len() <= MAX_URL;
            if kept && !closed.contains(&row.tab.0) {
                let title = match row.navigation_error {
                    Some(_) => String::new(),
                    None => row.title.chars().take(MAX_TITLE).collect(),
                };
                let url = url.to_owned();
                saved.tabs.push(SavedTab { url, title });
            }
            // Without a page of its own, the one before it.
            if Some(&row.tab) == shown {
                saved.shown = saved.tabs.len().saturating_sub(1);
            }
        }
        saved
    }
}

/// Writes the list as the tabs change.
pub(super) struct Saver {
    /// `None` keeps nothing.
    dir: Option<PathBuf>,
    written: SavedTabs,
    next: SavedTabs,
    due: Option<Instant>,
    /// Tabs the person closed, by id, which the list of the service has for a
    /// moment longer.
    closed: HashSet<String>,
    /// A tab that closed on its own since the last write.
    gone: Option<Tab>,
}

impl Saver {
    /// `written` is what the file has.
    pub fn new(dir: Option<&Path>, written: SavedTabs) -> Self {
        Self {
            dir: dir.map(Path::to_owned),
            next: written.clone(),
            written,
            due: None,
            closed: HashSet::new(),
            gone: None,
        }
    }

    pub fn note(&mut self, frame: &Frame, started: &HashMap<String, String>) {
        // The browser ended, and its tabs come back.
        if frame.browser_exit_message().is_some() {
            return;
        }
        self.next = SavedTabs::of(frame, started, &self.closed);
        if self.next == self.written {
            (self.due, self.gone) = (None, None);
        } else {
            self.due.get_or_insert_with(|| Instant::now() + SETTLED);
        }
    }

    /// The person closed `tab`: it does not come back, whatever happens next.
    pub fn close(&mut self, tab: &str, frame: &Frame, started: &HashMap<String, String>) {
        self.closed.insert(tab.to_owned());
        self.note(frame, started);
        self.write();
    }

    /// `tab` left the list of the service. Comes before the [`Self::note`]
    /// without it.
    pub fn left(&mut self, tab: &str) {
        if !self.closed.remove(tab) {
            self.gone = Some(Tab(tab.to_owned()));
            self.due = Some(Instant::now() + GONE);
        }
    }

    /// Whether the file has tabs, for a browser that ended.
    pub fn has_tabs(&self) -> bool {
        !self.written.tabs.is_empty()
    }

    /// Waits until there is something to write.
    pub async fn due(&self) {
        match self.due {
            Some(due) => tokio::time::sleep_until(due).await,
            None => std::future::pending().await,
        }
    }

    /// The tab that closed on its own, once: whether the browser still runs is
    /// to be known before the write, which waits a moment longer.
    pub fn gone(&mut self) -> Option<Tab> {
        let tab = self.gone.take()?;
        self.due = Some(Instant::now() + SETTLED);
        Some(tab)
    }

    pub fn write(&mut self) {
        (self.due, self.gone) = (None, None);
        let Some(dir) = self.dir.as_ref().filter(|_| self.next != self.written) else {
            return;
        };
        match self.next.write(dir) {
            Ok(()) => self.written.clone_from(&self.next),
            Err(error) => eprintln!("could not save the list of your tabs: {error}"),
        }
    }

    /// The app quits. What closed on its own just now may have closed for the
    /// same reason, as at the end of a desktop session.
    pub fn finish(&mut self) {
        if self.gone.is_none() {
            self.write();
        }
    }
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
        assert_eq!(SavedTabs::read(dir.path()), SavedTabs::default());
        let tab = |url: &str| SavedTab {
            url: url.into(),
            title: "Ünï \"code\"".into(),
        };
        let saved = SavedTabs {
            tabs: vec![tab("https://a.test/?q=1"), tab("https://b.test/")],
            shown: 1,
        };
        for _ in 0..2 {
            saved.write(dir.path()).unwrap();
            assert_eq!(SavedTabs::read(dir.path()), saved);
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
                r#"{"tabs": [{"url": 1}, {"url": "https://a.test/"}]}"#,
                1,
                0,
            ),
            (
                r#"{"tabs": [{"url": "https://a.test/"}], "shown": 7}"#,
                1,
                0,
            ),
        ] {
            std::fs::write(dir.path().join(FILE), text).unwrap();
            let read = SavedTabs::read(dir.path());
            assert_eq!((read.tabs.len(), read.shown), (tabs, shown), "{text}");
        }
    }

    #[test]
    fn a_tab_without_a_page_is_not_kept() {
        let mut open = frame(&["https://a.test/", BLANK, "https://c.test/", BLANK]);
        let started = HashMap::from([("t3".to_owned(), "https://d.test/".to_owned())]);
        let none = HashSet::new();
        let saved = SavedTabs::of(&open, &started, &none);
        assert_eq!(urls(&saved), ["https://a.test/", "https://c.test/"]);
        // One on its way has where it goes.
        let (tab, url) = ("t3".to_owned(), "https://d.test/".to_owned());
        open.apply(&Event::NavigationStarted { tab, url });
        let saved = SavedTabs::of(&open, &started, &none);
        assert_eq!(urls(&saved)[2], "https://d.test/");
        for (shown, kept) in [("t0", 0), ("t1", 0), ("t2", 1), ("t3", 2)] {
            assert!(open.tabs.select(&Tab(shown.into())));
            let saved = SavedTabs::of(&open, &started, &none);
            assert_eq!(saved.shown, kept, "{shown}");
        }
    }

    #[test]
    fn tabs_that_a_browser_closed_as_it_ended_stay_and_one_the_person_closed_goes() {
        let dir = tempfile::tempdir().unwrap();
        let on_disk = || urls(&SavedTabs::read(dir.path())).len();
        let mut open = frame(&["https://a.test/", "https://b.test/", "https://c.test/"]);
        let started = HashMap::new();
        let mut saver = Saver::new(Some(dir.path()), SavedTabs::default());
        saver.note(&open, &started);
        assert_eq!(on_disk(), 0);
        assert!(saver.due.is_some());
        saver.write();
        assert_eq!(on_disk(), 3);

        // At once, and before the service's list follows.
        saver.close("t0", &open, &started);
        assert_eq!(on_disk(), 2);
        let mut close = |saver: &mut Saver, tab: &str| {
            saver.left(tab);
            open.apply(&Event::TabClosed { tab: tab.into() });
            saver.note(&open, &started);
            open.clone()
        };
        close(&mut saver, "t0");
        assert!(saver.due.is_none(), "it is written already");

        // A page can close its own tab.
        let asked = Instant::now();
        close(&mut saver, "t1");
        saver.finish();
        assert_eq!(on_disk(), 2, "the app quits right after");
        assert!(saver.due.unwrap() >= asked + GONE);
        assert_eq!(saver.gone(), Some(Tab("t1".into())));
        assert!(saver.due.is_some() && saver.gone().is_none());
        saver.write();
        assert_eq!(on_disk(), 1);

        let mut ended = close(&mut saver, "t2");
        ended.apply(&Event::BrowserExited { crashed: true });
        saver.note(&ended, &started);
        assert!(saver.has_tabs());
        saver.finish();
        assert_eq!(on_disk(), 1, "the browser ended within that time");
    }
}
