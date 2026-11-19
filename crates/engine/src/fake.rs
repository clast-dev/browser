//! An in-memory engine for tests: tabs are entries in a map and every
//! snapshot shows the same canned page. The selector `button` locates its
//! visible button. It exercises SDK → socket → service →
//! engine without a browser. Enable with the `fake` feature.

use std::sync::Mutex;

use crate::{
    Area, Capability, Context, Engine, EngineError, PageSnapshot, Result, Screenshot, TabId,
    TabInfo,
};

pub const FAKE_TITLE: &str = "Fake page";
/// Navigating here never finishes, so tests can hold one workspace busy and
/// check that others still make progress.
pub const FAKE_BLOCKING_URL: &str = "fake:block";
pub const FAKE_SNAPSHOT: &str = "- document \"Fake page\"\n  - button \"Fake button\" [ref=e1]\n";

#[derive(Default)]
pub struct FakeEngine;

impl Engine for FakeEngine {
    type Context = FakeContext;

    fn capabilities(&self) -> &'static [Capability] {
        &[
            Capability::Open,
            Capability::Navigate,
            Capability::History,
            Capability::Snapshot,
            Capability::Locate,
        ]
    }

    async fn create_context(&self) -> Result<FakeContext> {
        Ok(FakeContext::default())
    }
}

/// One context: its own tabs in opening order behind its own lock.
#[derive(Default)]
pub struct FakeContext {
    tabs: Mutex<(u64, Vec<(String, Page)>)>,
}

struct Page {
    // Each entry names the document it was added to, so adjacent fragment
    // entries share a document when traversed.
    history: Vec<(String, u64)>,
    index: usize,
    revision: u64,
    next_ref: u64,
    current_ref: Option<u64>,
}

impl Page {
    fn info(&self) -> TabInfo {
        TabInfo {
            url: self.history[self.index].0.clone(),
            title: FAKE_TITLE.into(),
            revision: self.revision,
            can_go_back: self.index > 0,
            can_go_forward: self.index + 1 < self.history.len(),
        }
    }

    fn commit(&mut self) {
        self.revision += 1;
        self.current_ref = None;
    }

    fn traverse(&mut self, delta: isize) -> Result<()> {
        let index = self
            .index
            .checked_add_signed(delta)
            .filter(|i| *i < self.history.len())
            .ok_or_else(|| EngineError::NavigationFailed("no history entry".into()))?;
        if self.history[self.index].1 != self.history[index].1 {
            self.commit();
        }
        self.index = index;
        Ok(())
    }

    fn button_ref(&mut self) -> String {
        let n = self.current_ref.get_or_insert_with(|| {
            self.next_ref += 1;
            self.next_ref
        });
        format!("e{n}")
    }
}

impl FakeContext {
    fn with_tab<T>(
        &self,
        tab: &TabId,
        f: impl FnOnce(&mut Vec<(String, Page)>, usize) -> T,
    ) -> Result<T> {
        let mut tabs = self.tabs.lock().unwrap_or_else(|e| e.into_inner());
        let i = tabs
            .1
            .iter()
            .position(|(id, _)| *id == tab.0)
            .ok_or_else(|| EngineError::UnknownTab(tab.0.clone()))?;
        Ok(f(&mut tabs.1, i))
    }

    fn with_page<T>(&self, tab: &TabId, f: impl FnOnce(&mut Page) -> T) -> Result<T> {
        self.with_tab(tab, |tabs, i| f(&mut tabs[i].1))
    }
}

impl Context for FakeContext {
    async fn open_tab(&self, url: Option<&str>) -> Result<TabId> {
        let mut tabs = self.tabs.lock().unwrap_or_else(|e| e.into_inner());
        tabs.0 += 1;
        let id = format!("t{}", tabs.0);
        tabs.1.push((
            id.clone(),
            Page {
                history: vec![(url.unwrap_or("about:blank").to_owned(), 1)],
                index: 0,
                revision: 1,
                next_ref: 0,
                current_ref: None,
            },
        ));
        Ok(TabId(id))
    }

    async fn list_tabs(&self) -> Result<Vec<(TabId, TabInfo)>> {
        let tabs = self.tabs.lock().unwrap_or_else(|e| e.into_inner());
        Ok(tabs
            .1
            .iter()
            .map(|(id, page)| (TabId(id.clone()), page.info()))
            .collect())
    }

    async fn close_tab(&self, tab: &TabId) -> Result<()> {
        self.with_tab(tab, |tabs, i| {
            tabs.remove(i);
        })
    }

    async fn tab_info(&self, tab: &TabId) -> Result<TabInfo> {
        self.with_page(tab, |page| page.info())
    }

    async fn navigate(&self, tab: &TabId, url: &str) -> Result<()> {
        if url == FAKE_BLOCKING_URL {
            self.with_page(tab, |_| ())?;
            std::future::pending::<()>().await;
        }
        self.with_page(tab, |page| {
            let (current, document) = &page.history[page.index];
            // As in Chromium: a URL with a fragment on the same document
            // stays in it, even the very same URL.
            let document =
                if url.contains('#') && url.split('#').next() == current.split('#').next() {
                    *document
                } else {
                    page.commit();
                    page.revision
                };
            page.history.truncate(page.index + 1);
            page.history.push((url.to_owned(), document));
            page.index += 1;
        })
    }

    async fn back(&self, tab: &TabId) -> Result<()> {
        self.with_page(tab, |page| page.traverse(-1))?
    }

    async fn forward(&self, tab: &TabId) -> Result<()> {
        self.with_page(tab, |page| page.traverse(1))?
    }

    async fn reload(&self, tab: &TabId) -> Result<()> {
        self.with_page(tab, Page::commit)
    }

    async fn stop(&self, tab: &TabId) -> Result<()> {
        self.with_page(tab, |_| ())
    }

    async fn snapshot(&self, tab: &TabId) -> Result<PageSnapshot> {
        self.with_page(tab, |page| PageSnapshot {
            url: page.history[page.index].0.clone(),
            text: FAKE_SNAPSHOT.replace("e1", &page.button_ref()),
            revision: page.revision,
        })
    }

    async fn locate(&self, tab: &TabId, selector: &str) -> Result<Option<String>> {
        self.with_page(tab, |page| match selector {
            "button" => Ok(Some(page.button_ref())),
            s if s.contains("((") => Err(EngineError::InvalidSelector(s.into())),
            _ => Ok(None),
        })?
    }

    async fn is_visible(&self, tab: &TabId, r: &str) -> Result<bool> {
        self.with_page(tab, |page| {
            match r.strip_prefix('e').and_then(|n| n.parse::<u64>().ok()) {
                Some(n) if Some(n) == page.current_ref => Ok(true),
                Some(n) if n > 0 && n <= page.next_ref => Err(EngineError::StaleRef(r.into())),
                _ => Err(EngineError::UnknownRef(r.into())),
            }
        })?
    }

    async fn click(&self, _: &TabId, _: &str) -> Result<()> {
        Err(EngineError::Unsupported(Capability::Input))
    }

    async fn type_text(&self, _: &TabId, _: &str, _: &str) -> Result<()> {
        Err(EngineError::Unsupported(Capability::Input))
    }

    async fn screenshot(&self, _: &TabId, _: &Area) -> Result<Screenshot> {
        Err(EngineError::Unsupported(Capability::Screenshot))
    }
}
