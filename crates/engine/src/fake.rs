//! An in-memory engine for tests: tabs are entries in a map and every
//! snapshot is the same canned page. The selector `button` locates its one
//! button, `e1`, which is visible. It exercises SDK → socket → service →
//! engine without a browser. Enable with the `fake` feature.

use std::sync::Mutex;

use crate::{Area, Capability, Context, Engine, EngineError, PageSnapshot, Result, TabId, TabInfo};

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
            Capability::Snapshot,
            Capability::Locate,
        ]
    }

    async fn create_context(&self) -> Result<FakeContext> {
        Ok(FakeContext::default())
    }
}

/// One context: its own tabs (id, URL) in opening order behind its own lock.
#[derive(Default)]
pub struct FakeContext {
    tabs: Mutex<(u64, Vec<(String, String)>)>,
}

impl FakeContext {
    fn with_tab<T>(
        &self,
        tab: &TabId,
        f: impl FnOnce(&mut Vec<(String, String)>, usize) -> T,
    ) -> Result<T> {
        let mut tabs = self.tabs.lock().unwrap_or_else(|e| e.into_inner());
        let i = tabs
            .1
            .iter()
            .position(|(id, _)| *id == tab.0)
            .ok_or_else(|| EngineError::UnknownTab(tab.0.clone()))?;
        Ok(f(&mut tabs.1, i))
    }

    fn url(&self, tab: &TabId) -> Result<String> {
        self.with_tab(tab, |tabs, i| tabs[i].1.clone())
    }
}

impl Context for FakeContext {
    async fn open_tab(&self, url: Option<&str>) -> Result<TabId> {
        let mut tabs = self.tabs.lock().unwrap_or_else(|e| e.into_inner());
        tabs.0 += 1;
        let id = format!("t{}", tabs.0);
        tabs.1
            .push((id.clone(), url.unwrap_or("about:blank").to_owned()));
        Ok(TabId(id))
    }

    async fn list_tabs(&self) -> Result<Vec<(TabId, TabInfo)>> {
        let tabs = self.tabs.lock().unwrap_or_else(|e| e.into_inner());
        Ok(tabs
            .1
            .iter()
            .map(|(id, url)| {
                let info = TabInfo {
                    url: url.clone(),
                    title: FAKE_TITLE.into(),
                };
                (TabId(id.clone()), info)
            })
            .collect())
    }

    async fn close_tab(&self, tab: &TabId) -> Result<()> {
        self.with_tab(tab, |tabs, i| {
            tabs.remove(i);
        })
    }

    async fn tab_info(&self, tab: &TabId) -> Result<TabInfo> {
        Ok(TabInfo {
            url: self.url(tab)?,
            title: FAKE_TITLE.into(),
        })
    }

    async fn navigate(&self, tab: &TabId, url: &str) -> Result<()> {
        self.url(tab)?;
        if url == FAKE_BLOCKING_URL {
            std::future::pending::<()>().await;
        }
        self.with_tab(tab, |tabs, i| tabs[i].1 = url.to_owned())
    }

    async fn snapshot(&self, tab: &TabId) -> Result<PageSnapshot> {
        Ok(PageSnapshot {
            url: self.url(tab)?,
            text: FAKE_SNAPSHOT.into(),
        })
    }

    async fn locate(&self, tab: &TabId, selector: &str) -> Result<Option<String>> {
        self.url(tab)?;
        match selector {
            "button" => Ok(Some("e1".into())),
            s if s.contains("((") => Err(EngineError::InvalidSelector(s.into())),
            _ => Ok(None),
        }
    }

    async fn is_visible(&self, tab: &TabId, r: &str) -> Result<bool> {
        self.url(tab)?;
        match r {
            "e1" => Ok(true),
            _ => Err(EngineError::UnknownRef(r.into())),
        }
    }

    async fn click(&self, _: &TabId, _: &str) -> Result<()> {
        Err(EngineError::Unsupported(Capability::Input))
    }

    async fn type_text(&self, _: &TabId, _: &str, _: &str) -> Result<()> {
        Err(EngineError::Unsupported(Capability::Input))
    }

    async fn screenshot(&self, _: &TabId, _: &Area) -> Result<Vec<u8>> {
        Err(EngineError::Unsupported(Capability::Screenshot))
    }
}
