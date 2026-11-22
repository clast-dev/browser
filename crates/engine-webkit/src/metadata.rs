use std::cell::RefCell;

use clast_browser_engine::{TabId, TabInfo};
use objc2_web_kit::WKWebView;
use tokio::sync::broadcast;

/// Metadata for a committed document. The sequence orders updates within
/// one native tab, including updates that retain the same page revision.
#[derive(Clone, Debug)]
pub struct TabMetadata {
    pub sequence: u64,
    pub info: TabInfo,
}

pub(super) struct Metadata {
    tab: TabId,
    current: RefCell<TabMetadata>,
    sender: broadcast::WeakSender<(TabId, TabMetadata)>,
}

impl Metadata {
    pub(super) fn new(tab: TabId, sender: broadcast::WeakSender<(TabId, TabMetadata)>) -> Self {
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
            }
        };
        let mut current = self.current.borrow_mut();
        let previous = &current.info;
        if previous.revision != info.revision
            || previous.url != info.url
            || previous.title != info.title
            || previous.can_go_back != info.can_go_back
            || previous.can_go_forward != info.can_go_forward
        {
            current.sequence += 1;
            current.info = info;
            if let Some(sender) = self.sender.upgrade() {
                let _ = sender.send((self.tab.clone(), current.clone()));
            }
        }
    }
}
