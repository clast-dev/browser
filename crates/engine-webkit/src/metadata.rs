use std::cell::RefCell;

use clast_browser_engine::{TabId, TabInfo};
use objc2_web_kit::WKWebView;
use tokio::sync::broadcast;

/// How the tab's latest main-frame load stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoadPhase {
    Running,
    Finished,
    Failed,
}

/// The tab's latest main-frame load, whoever started it. `id` counts the
/// loads this native view has started; 0 means none yet. A load abandoned
/// for a newer one is never settled: the newer `id` replaces it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadStatus {
    pub id: u64,
    pub url: String,
    pub phase: LoadPhase,
}

/// Metadata for a committed document and the tab's latest load. The
/// sequence orders updates within one native tab, including updates that
/// retain the same page revision.
#[derive(Clone, Debug)]
pub struct TabMetadata {
    pub sequence: u64,
    pub info: TabInfo,
    pub load: LoadStatus,
}

pub(super) struct Metadata {
    tab: TabId,
    current: RefCell<TabMetadata>,
    sender: broadcast::WeakSender<(TabId, TabMetadata)>,
}

impl Metadata {
    pub(super) fn new(
        tab: TabId,
        opener: Option<TabId>,
        sender: broadcast::WeakSender<(TabId, TabMetadata)>,
    ) -> Self {
        Self {
            tab,
            current: RefCell::new(TabMetadata {
                sequence: 0,
                info: TabInfo {
                    url: "about:blank".into(),
                    title: String::new(),
                    revision: 0,
                    can_go_back: false,
                    can_go_forward: false,
                    opener,
                },
                load: LoadStatus {
                    id: 0,
                    url: String::new(),
                    phase: LoadPhase::Finished,
                },
            }),
            sender,
        }
    }

    pub(super) fn current(&self) -> TabMetadata {
        self.current.borrow().clone()
    }

    pub(super) fn refresh(&self, view: &WKWebView, revision: u64, committed: bool) {
        // SAFETY: the navigation delegate reads the view only on AppKit.
        let info = unsafe {
            // URL can be provisional before a commit. Loading KVO will
            // refresh all fields once WebKit settles a change or failure.
            if !committed && view.isLoading() {
                return;
            }
            TabInfo {
                url: view
                    .URL()
                    .and_then(|url| url.absoluteString())
                    .map_or_else(|| "about:blank".into(), |url| url.to_string()),
                title: view
                    .title()
                    .map_or_else(String::new, |title| title.to_string()),
                revision,
                can_go_back: view.canGoBack(),
                can_go_forward: view.canGoForward(),
                opener: self.current.borrow().info.opener.clone(),
            }
        };
        let changed = {
            let previous = &self.current.borrow().info;
            previous.revision != info.revision
                || previous.url != info.url
                || previous.title != info.title
                || previous.can_go_back != info.can_go_back
                || previous.can_go_forward != info.can_go_forward
        };
        if changed {
            self.publish(|current| current.info = info);
        }
    }

    /// A new load replaces the latest one.
    pub(super) fn start_load(&self, url: String) {
        self.publish(|current| {
            current.load = LoadStatus {
                id: current.load.id + 1,
                url,
                phase: LoadPhase::Running,
            };
        });
    }

    /// Names the running load by its committed document, which a redirect
    /// can change. The commit's own metadata update carries it.
    pub(super) fn retarget_load(&self, url: String) {
        self.current.borrow_mut().load.url = url;
    }

    pub(super) fn end_load(&self, phase: LoadPhase) {
        if self.current.borrow().load.phase == LoadPhase::Running {
            self.publish(|current| current.load.phase = phase);
        }
    }

    /// Sends the tab's metadata as it is, for a tab a page opened: it may
    /// never load a document (`javascript:` URLs) to send any.
    pub(super) fn announce(&self) {
        self.publish(|_| {});
    }

    fn publish(&self, change: impl FnOnce(&mut TabMetadata)) {
        let update = {
            let mut current = self.current.borrow_mut();
            change(&mut current);
            current.sequence += 1;
            current.clone()
        };
        if let Some(sender) = self.sender.upgrade() {
            let _ = sender.send((self.tab.clone(), update));
        }
    }
}
