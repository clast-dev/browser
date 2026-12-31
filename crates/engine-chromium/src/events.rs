//! Tab events from CDP, one task per loaded tab: its session's page events,
//! in the order the browser sent them.
//!
//! Chromium reports a title only when a navigation commits, never when
//! `document.title` changes later, so titles come from [`TITLE_WATCH`]: a
//! script in an isolated world of every new main-frame document that calls
//! the [`TITLE_BINDING`] binding, which the page's own scripts cannot reach.

use clast_browser_engine::{LoadState, TabEvent, TabEventKind, TabId};
use serde_json::Value;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::broadcast::{self, error::RecvError};

use crate::cdp::Event;
// Page-controlled text (URLs, titles) is cut like console text, so a page
// cannot make every buffered event huge.
use crate::evidence::bounded;

/// The isolated world [`TITLE_WATCH`] runs in; the binding exists only there.
pub const TITLE_WORLD: &str = "clast-events";
pub const TITLE_BINDING: &str = "clastTitle";

/// Reports the main document's title and URL whenever the title changes.
/// The isolated world shares the page's DOM, not its scripts.
pub const TITLE_WATCH: &str = "(() => {
    if (window !== window.top) return;
    let last = null;
    const report = () => {
        const title = document.title;
        if (title === last) return;
        last = title;
        clastTitle(JSON.stringify({ title, url: location.href }));
    };
    new MutationObserver(report).observe(document, {
        subtree: true, childList: true, characterData: true,
    });
    // Back from the back-forward cache, this script and `last` come back
    // too: report the title again, the stream has moved on since.
    addEventListener('pageshow', (e) => {
        if (e.persisted) { last = null; report(); }
    });
    report();
})()";

/// Sends `tab`'s events to `out` until the browser's stream closes or the
/// task is aborted with its tab. Chromium names a page's main frame by its
/// target id. With a `gate`, nothing is sent before it opens (events wait
/// in `events`), and nothing at all if it is dropped instead. Each send
/// happens under the tab's `open` lock and only while it is true, so none
/// follows the tab's close. Returns true when the browser detached the
/// session: its page is gone, whoever closed it (#682).
pub async fn watch(
    mut events: broadcast::Receiver<Event>,
    session: String,
    target: String,
    (tab, open, leaving): (TabId, Arc<Mutex<bool>>, Arc<AtomicBool>),
    out: broadcast::Sender<TabEvent>,
    gate: Option<tokio::sync::oneshot::Receiver<()>>,
    ended: impl Fn() -> bool,
) -> bool {
    if let Some(gate) = gate
        && gate.await.is_err()
    {
        return false;
    }
    let mut page = Page {
        main: target,
        pending: None,
        loading: None,
        first: First::default(),
    };
    loop {
        let kinds = match events.recv().await {
            Ok(ev) if detached(&ev, &session) => return true,
            Ok(ev) if ev.session.as_deref() == Some(&session) => page.on(&ev.method, &ev.params),
            Ok(_) => Vec::new(),
            // The browser's stream is shared by every tab; a busy one can
            // push this tab's events out, its end too. Say so rather than drop
            // quietly.
            Err(RecvError::Lagged(_)) if ended() => return true,
            Err(RecvError::Lagged(_)) => vec![TabEventKind::Missed],
            Err(RecvError::Closed) => return false,
        };
        let open = open.lock().unwrap_or_else(|e| e.into_inner());
        if !*open {
            return false;
        }
        if leaving.load(Ordering::Relaxed) {
            continue;
        }
        for kind in kinds {
            let _ = out.send(TabEvent {
                tab: tab.clone(),
                kind,
            });
        }
    }
}

/// One tab's main frame, as its events tell it.
struct Page {
    /// The main frame's id: the target's.
    main: String,
    /// A navigation that started and has not committed yet.
    pending: Option<String>,
    /// The committed document whose load event has not fired yet.
    loading: Option<String>,
    first: First,
}

/// How far a tab's first page is.
#[derive(Clone, Copy, Default, PartialEq)]
enum First {
    #[default]
    Awaited,
    /// None came. What Chromium says next is of the blank page under it.
    Failed,
    Past,
}

impl Page {
    fn on(&mut self, method: &str, p: &Value) -> Vec<TabEventKind> {
        let in_main = str_at(p, "/frameId") == Some(self.main.as_str());
        match method {
            "Page.frameStartedNavigating" if in_main => {
                // Same-document ones end in `navigatedWithinDocument` only.
                let kind = str_at(p, "/navigationType");
                let Some(url) = str_at(p, "/url") else {
                    return Vec::new();
                };
                if matches!(kind, Some("sameDocument" | "historySameDocument")) {
                    return Vec::new();
                }
                let url = bounded(url);
                self.pending = Some(url.clone());
                vec![TabEventKind::NavigationStarted { url }]
            }
            // A document's load state starts at its commit, so every
            // `loading` is followed by that document's `complete` (or a
            // newer document).
            "Page.frameNavigated" if p.pointer("/frame/parentId").is_none() => {
                let Some(url) = str_at(p, "/frame/url") else {
                    return Vec::new();
                };
                self.pending = None;
                self.first = First::Past;
                let fragment = str_at(p, "/frame/urlFragment").unwrap_or("");
                let url = bounded(&format!("{url}{fragment}"));
                // A document back from the back-forward cache is loaded
                // already and fires no load event again (Codex review on
                // #673); `navigation.rs` treats it as done the same way.
                if str_at(p, "/type") == Some("BackForwardCacheRestore") {
                    self.loading = None;
                    return vec![
                        TabEventKind::NavigationCommitted { url, person: false },
                        TabEventKind::Load(LoadState::Complete),
                    ];
                }
                self.loading = Some(url.clone());
                vec![
                    TabEventKind::NavigationCommitted { url, person: false },
                    TabEventKind::Load(LoadState::Loading),
                ]
            }
            // A script writes a document of its own there.
            "Page.documentOpened"
                if str_at(p, "/frame/id") == Some(self.main.as_str())
                    && self.first == First::Failed =>
            {
                self.first = First::Past;
                Vec::new()
            }
            // Chromium says so of the blank page the tab began with, but
            // never that it is complete (#801).
            "Page.lifecycleEvent"
                if in_main
                    && str_at(p, "/name") == Some("DOMContentLoaded")
                    && self.first == First::Failed =>
            {
                self.first = First::Past;
                Vec::new()
            }
            "Page.lifecycleEvent" if in_main && str_at(p, "/name") == Some("load") => {
                self.loading = None;
                vec![TabEventKind::Load(LoadState::Complete)]
            }
            // Loading stopped before a navigation finished: no document
            // came (an HTTP 204, a download), or its load event never fired
            // (stopped, connection dropped). Either way it is over.
            // Both can be unfinished (a redirect started while the document
            // loaded); one stop ends both, the older first.
            "Page.frameStoppedLoading" if in_main => {
                if self.first == First::Awaited && self.pending.is_some() {
                    self.first = First::Failed;
                }
                [self.loading.take(), self.pending.take()]
                    .into_iter()
                    .flatten()
                    .map(|url| TabEventKind::NavigationFailed { url })
                    .collect()
            }
            _ => page_event(method, p, &self.main).into_iter().collect(),
        }
    }
}

/// Events that need no state.
fn page_event(method: &str, p: &Value, main: &str) -> Option<TabEventKind> {
    let in_main = || str_at(p, "/frameId") == Some(main);
    Some(match method {
        "Page.navigatedWithinDocument" if in_main() => TabEventKind::UrlChanged {
            url: bounded(str_at(p, "/url")?),
        },
        "Page.lifecycleEvent" if in_main() => match str_at(p, "/name")? {
            "DOMContentLoaded" => TabEventKind::Load(LoadState::Interactive),
            "load" => TabEventKind::Load(LoadState::Complete),
            _ => return None,
        },
        "Page.javascriptDialogOpening" => {
            TabEventKind::DialogOpened(crate::cdp::dialog_of(p)?, None)
        }
        "Page.javascriptDialogClosed" => TabEventKind::DialogClosed,
        "Runtime.bindingCalled" if str_at(p, "/name") == Some(TITLE_BINDING) => {
            let report: Value =
                clast_browser_engine::from_page_json(str_at(p, "/payload")?).ok()?;
            TabEventKind::TitleChanged {
                url: bounded(str_at(&report, "/url")?),
                title: bounded(str_at(&report, "/title")?),
            }
        }
        _ => return None,
    })
}

fn str_at<'a>(v: &'a Value, pointer: &str) -> Option<&'a str> {
    v.pointer(pointer).and_then(Value::as_str)
}

/// Whether `ev` ends `session`: the browser reports the detach on its own
/// session, and the page's session may say so too before it goes.
pub(crate) fn detached(ev: &Event, session: &str) -> bool {
    match ev.session.as_deref() {
        None => {
            ev.method == "Target.detachedFromTarget"
                && str_at(&ev.params, "/sessionId") == Some(session)
        }
        Some(s) => s == session && ev.method == "Inspector.detached",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn main_frame_events_map_and_subframes_do_not() {
        let mut page = Page {
            main: "T".into(),
            pending: None,
            loading: None,
            first: First::default(),
        };
        let started =
            json!({"frameId": "T", "url": "http://a/", "navigationType": "differentDocument"});
        assert_eq!(
            page.on("Page.frameStartedNavigating", &started),
            vec![TabEventKind::NavigationStarted {
                url: "http://a/".into()
            }]
        );
        let main = json!({"frame": {"id": "T", "url": "http://a/", "urlFragment": "#top"}});
        assert_eq!(
            page.on("Page.frameNavigated", &main),
            vec![
                TabEventKind::NavigationCommitted {
                    url: "http://a/#top".into(),
                    person: false,
                },
                TabEventKind::Load(LoadState::Loading),
            ]
        );
        let load = json!({"frameId": "T", "name": "load"});
        assert_eq!(
            page.on("Page.lifecycleEvent", &load),
            vec![TabEventKind::Load(LoadState::Complete)]
        );
        let stopped = json!({"frameId": "T"});
        assert_eq!(page.on("Page.frameStoppedLoading", &stopped), vec![]);

        // A fragment move is no navigation and starts no load state.
        let same = json!({"frameId": "T", "url": "http://a/#x", "navigationType": "sameDocument"});
        assert_eq!(page.on("Page.frameStartedNavigating", &same), vec![]);
        assert_eq!(page.on("Page.frameStartedLoading", &stopped), vec![]);
        assert_eq!(page.on("Page.frameStoppedLoading", &stopped), vec![]);

        let sub = json!({"frameId": "F", "name": "load"});
        assert_eq!(page.on("Page.lifecycleEvent", &sub), vec![]);
        let child = json!({"frame": {"id": "F", "parentId": "T", "url": "http://b/"}});
        assert_eq!(page.on("Page.frameNavigated", &child), vec![]);
    }

    /// #801: a tab whose first page was stopped does not load.
    #[test]
    fn the_blank_page_under_a_stopped_first_one_loads_nothing() {
        let mut page = Page {
            main: "T".into(),
            pending: None,
            loading: None,
            first: First::default(),
        };
        let started =
            json!({"frameId": "T", "url": "http://a/", "navigationType": "differentDocument"});
        assert_eq!(page.on("Page.frameStartedNavigating", &started).len(), 1);
        let stopped = json!({"frameId": "T"});
        assert_eq!(
            page.on("Page.frameStoppedLoading", &stopped),
            vec![TabEventKind::NavigationFailed {
                url: "http://a/".into()
            }]
        );
        let ready = json!({"frameId": "T", "name": "DOMContentLoaded"});
        assert_eq!(page.on("Page.lifecycleEvent", &ready), vec![]);
        // A document a script writes there counts, also when Chromium said
        // nothing of the blank page.
        let interactive = vec![TabEventKind::Load(LoadState::Interactive)];
        assert_eq!(page.on("Page.lifecycleEvent", &ready), interactive);
        page.first = First::Failed;
        let opened = json!({"frame": {"id": "T", "url": "about:blank"}});
        assert_eq!(page.on("Page.documentOpened", &opened), vec![]);
        assert_eq!(page.on("Page.lifecycleEvent", &ready), interactive);
    }

    /// A back-forward-cache restore is complete at its commit, and the stop
    /// after it ends nothing (Codex review on #673).
    #[test]
    fn a_cached_restore_is_complete_at_once() {
        let mut page = Page {
            main: "T".into(),
            pending: None,
            loading: None,
            first: First::default(),
        };
        let back = json!({"frameId": "T", "url": "http://a/", "navigationType": "historyDifferentDocument"});
        assert_eq!(page.on("Page.frameStartedNavigating", &back).len(), 1);
        let restored =
            json!({"frame": {"id": "T", "url": "http://a/"}, "type": "BackForwardCacheRestore"});
        assert_eq!(
            page.on("Page.frameNavigated", &restored),
            vec![
                TabEventKind::NavigationCommitted {
                    url: "http://a/".into(),
                    person: false,
                },
                TabEventKind::Load(LoadState::Complete),
            ]
        );
        let stopped = json!({"frameId": "T"});
        assert_eq!(page.on("Page.frameStoppedLoading", &stopped), vec![]);
    }

    /// A navigation that never commits (an HTTP 204) ends as failed instead
    /// of leaving the tab "loading" (Codex review on #673).
    #[test]
    fn a_navigation_that_never_commits_fails() {
        let mut page = Page {
            main: "T".into(),
            pending: None,
            loading: None,
            first: First::default(),
        };
        let history = json!({"frameId": "T", "url": "http://a/204", "navigationType": "historyDifferentDocument"});
        assert_eq!(page.on("Page.frameStartedNavigating", &history).len(), 1);
        let stopped = json!({"frameId": "T"});
        assert_eq!(
            page.on("Page.frameStoppedLoading", &stopped),
            vec![TabEventKind::NavigationFailed {
                url: "http://a/204".into()
            }]
        );
        assert_eq!(page.on("Page.frameStoppedLoading", &stopped), vec![]);

        // Committed, then stopped before its load event (Codex review
        // round 2 on #673): over as well.
        let main = json!({"frame": {"id": "T", "url": "http://a/slow"}});
        assert_eq!(page.on("Page.frameNavigated", &main).len(), 2);
        assert_eq!(
            page.on("Page.frameStoppedLoading", &stopped),
            vec![TabEventKind::NavigationFailed {
                url: "http://a/slow".into()
            }]
        );

        // A redirect started while the document still loads; one stop
        // ends both, and a later stop ends nothing (round 3).
        assert_eq!(page.on("Page.frameNavigated", &main).len(), 2);
        let redirect =
            json!({"frameId": "T", "url": "http://a/next", "navigationType": "differentDocument"});
        assert_eq!(page.on("Page.frameStartedNavigating", &redirect).len(), 1);
        assert_eq!(
            page.on("Page.frameStoppedLoading", &stopped),
            vec![
                TabEventKind::NavigationFailed {
                    url: "http://a/slow".into()
                },
                TabEventKind::NavigationFailed {
                    url: "http://a/next".into()
                },
            ]
        );
        assert_eq!(page.on("Page.frameStoppedLoading", &stopped), vec![]);
    }

    #[test]
    fn dialogs_opening_and_closing_are_events() {
        let opening = json!({"type": "confirm", "message": "Sure?", "defaultPrompt": ""});
        assert_eq!(
            page_event("Page.javascriptDialogOpening", &opening, "T"),
            Some(TabEventKind::DialogOpened(
                clast_browser_engine::Dialog {
                    kind: clast_browser_engine::DialogKind::Confirm,
                    url: String::new(),
                    message: "Sure?".into(),
                    default_prompt: None,
                },
                None
            ))
        );
        let closed = json!({"result": false});
        assert_eq!(
            page_event("Page.javascriptDialogClosed", &closed, "T"),
            Some(TabEventKind::DialogClosed)
        );
    }

    #[test]
    fn a_title_report_is_a_title_change() {
        let payload = json!({"title": "A", "url": "http://a/"}).to_string();
        let called = json!({"name": TITLE_BINDING, "payload": payload});
        assert_eq!(
            page_event("Runtime.bindingCalled", &called, "T"),
            Some(TabEventKind::TitleChanged {
                url: "http://a/".into(),
                title: "A".into()
            })
        );
        let other = json!({"name": "pageBinding", "payload": payload});
        assert_eq!(page_event("Runtime.bindingCalled", &other, "T"), None);
        let garbled = json!({"name": TITLE_BINDING, "payload": "not json"});
        assert_eq!(page_event("Runtime.bindingCalled", &garbled, "T"), None);

        // A page-made megabyte URL is cut before it is buffered (Codex
        // review on #673).
        let huge = format!("http://a/#{}", "x".repeat(1 << 20));
        let moved = json!({"frameId": "T", "url": huge});
        let payload = json!({"title": "A", "url": huge}).to_string();
        let titled = json!({"name": TITLE_BINDING, "payload": payload});
        for event in [
            page_event("Page.navigatedWithinDocument", &moved, "T"),
            page_event("Runtime.bindingCalled", &titled, "T"),
        ] {
            let url = match event {
                Some(TabEventKind::UrlChanged { url } | TabEventKind::TitleChanged { url, .. }) => {
                    url
                }
                other => panic!("{other:?}"),
            };
            assert!(url.len() < 9 << 10, "{} bytes", url.len());
        }
    }
}
