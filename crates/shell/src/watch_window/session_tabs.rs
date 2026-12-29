//! The open tabs of the watched session, which the sidebar lists by name.

use std::time::Duration;

use clast_browser_sdk::{AnyEndpoint, Error, ErrorCode, RemoteFailure};
use tokio::sync::watch;
use tokio::time::timeout;

use crate::sessions::{canonical, clean, cut};

/// How often the window reads the tab list.
const POLL: Duration = Duration::from_secs(1);
/// The longest wait between reads while the service does not answer.
const MAX_POLL: Duration = Duration::from_secs(8);

/// Longer labels end in an ellipsis.
const MAX_LABEL: usize = 28;

const CLOSED: &str = "This tab was closed. Choose another tab of the session.";

#[derive(Clone, Debug, PartialEq)]
pub(super) struct SessionTab {
    pub id: String,
    pub label: String,
}

impl SessionTab {
    pub fn new(id: &str, title: &str, url: &str) -> Self {
        let id = canonical(id);
        Self {
            label: label(&id, title, url),
            id,
        }
    }
}

/// The page's title, else its address, else the tab's id.
fn label(id: &str, title: &str, url: &str) -> String {
    let text = [clean(title), clean(url)]
        .into_iter()
        .find(|text| !text.is_empty())
        .unwrap_or_else(|| format!("Tab {id}"));
    cut(&text, MAX_LABEL)
}

/// Whether a tab list the service gave leaves out the watched tab.
fn is_gone(tabs: &[SessionTab], watched: &str) -> bool {
    let watched = canonical(watched);
    !tabs.iter().any(|tab| tab.id == watched)
}

/// What an ended watch says: to choose another tab when the watched one is
/// gone and there is another, else `message`, the watch's own reason.
pub(super) fn ended_notice<'a>(tabs: &[SessionTab], watched: &str, message: &'a str) -> &'a str {
    if !tabs.is_empty() && is_gone(tabs, watched) {
        CLOSED
    } else {
        message
    }
}

/// How long to wait before the next read, after one that waited `last`.
pub(super) fn next_poll(last: Duration, answered: bool) -> Duration {
    if answered {
        POLL
    } else {
        (last * 2).clamp(POLL, MAX_POLL)
    }
}

/// The tab after or before the watched one, around the ends. From a watched
/// tab that is gone, the first or the last.
pub(super) fn neighbor<'a>(
    tabs: &'a [SessionTab],
    watched: &str,
    forward: bool,
) -> Option<&'a SessionTab> {
    let at = tabs.iter().position(|tab| tab.id == watched);
    tabs.get(crate::ui::sessions::neighbor(tabs.len(), at, forward)?)
}

/// Reads the session's tabs while the window is open. The listing never
/// wakes or starts the browser. `None` until the first answer.
pub(super) async fn poll_tabs(
    endpoint: AnyEndpoint,
    session: String,
    updates: watch::Sender<Option<Vec<SessionTab>>>,
) {
    let mut client = None;
    let mut wait = Duration::ZERO;
    let mut refused = false;
    // Signing in to a server takes longer. It has limits of its own.
    let within = match endpoint {
        AnyEndpoint::Local(_) => Duration::from_secs(3),
        AnyEndpoint::Remote(_) => Duration::MAX,
    };
    loop {
        tokio::select! {
            () = updates.closed() => return,
            () = tokio::time::sleep(wait) => {}
        }
        // Another look would ask the person to sign in again. A tab they choose
        // does that.
        if refused && matches!(&endpoint, AnyEndpoint::Remote(server) if !server.is_connected()) {
            continue;
        }
        let list = timeout(within, async {
            let client = match &mut client {
                Some(client) => client,
                None => client.insert(match &endpoint {
                    AnyEndpoint::Local(endpoint) => endpoint.driver().await?,
                    AnyEndpoint::Remote(server) => server.for_person().await?,
                }),
            };
            client.browser().session_tabs(&session).await
        });
        let listed = tokio::select! {
            () = updates.closed() => return,
            listed = list => listed,
        };
        wait = next_poll(wait, matches!(listed, Ok(Ok(_))));
        refused = matches!(
            listed,
            Ok(Err(Error::Remote {
                reason: RemoteFailure::SignIn,
                ..
            }))
        );
        match listed {
            Ok(Ok(tabs)) => {
                let tabs: Vec<_> = tabs
                    .iter()
                    .map(|tab| SessionTab::new(&tab.tab.0, &tab.title.text, &tab.url))
                    .collect();
                updates.send_if_modified(|current| {
                    let changed = current.as_ref() != Some(&tabs);
                    if changed {
                        *current = Some(tabs);
                    }
                    changed
                });
            }
            Ok(Err(error)) if error.code() == Some(ErrorCode::UnknownSession) => {
                // The session is gone: no stale rows, no more polling.
                updates.send_if_modified(|current| current.take().is_some());
                return;
            }
            _ => client = None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_prefer_the_title_then_the_address_then_the_id() {
        assert_eq!(label("t1", "Inbox", "https://a.test/"), "Inbox");
        assert_eq!(label("t1", "  ", "https://a.test/x"), "https://a.test/x");
        assert_eq!(label("t7", "", ""), "Tab t7");
    }

    #[test]
    fn labels_cut_long_text_and_drop_what_a_page_could_abuse() {
        let long = label("t1", &"w".repeat(100), "");
        assert_eq!(long.chars().count(), MAX_LABEL);
        assert!(long.ends_with('…'));
        assert_eq!(label("t1", "a\n\tb\u{0}  c\u{202e}d", ""), "a b c d");
        assert_eq!(
            label("t1", "\u{200f}\u{202e}", "https://a.test/"),
            "https://a.test/"
        );
        assert_eq!(
            label("t1", &"é".repeat(MAX_LABEL), ""),
            "é".repeat(MAX_LABEL)
        );
    }

    #[test]
    fn a_tab_list_keeps_its_order_and_compares_by_value() {
        let list = |tabs: [(&str, &str); 2]| {
            tabs.map(|(id, title)| SessionTab::new(id, title, ""))
                .to_vec()
        };
        let before = list([("a", "One"), ("b", "Two")]);
        assert_eq!(before, list([("a", "One"), ("b", "Two")]));
        assert_ne!(before, list([("a", "One"), ("b", "2")]));
        assert_ne!(before, list([("b", "Two"), ("a", "One")]));
    }

    #[test]
    fn the_watched_tab_is_gone_when_the_list_leaves_it_out() {
        let tabs = vec![SessionTab::new("a", "One", "")];
        assert!(!is_gone(&tabs, "a"));
        assert!(is_gone(&tabs, "b"));
        assert!(is_gone(&[], "a"));
    }

    #[test]
    fn an_ended_watch_offers_another_tab_only_when_there_is_one() {
        let tabs = vec![SessionTab::new("a", "One", "")];
        assert_eq!(ended_notice(&tabs, "b", "Why."), CLOSED);
        assert_eq!(ended_notice(&tabs, "a", "Why."), "Why.");
        assert_eq!(ended_notice(&[], "a", "Why."), "Why.");
    }

    #[test]
    fn an_alias_names_the_same_tab_as_its_id() {
        assert_eq!(canonical("t1@0"), "t1");
        assert_eq!(canonical("t1@01"), "t1@1");
        assert_eq!(canonical("t1@x"), "t1@x");
        let tabs = vec![SessionTab::new("t1@0", "One", "")];
        assert_eq!(tabs[0].id, "t1");
        assert!(!is_gone(&tabs, "t1@0"));
        assert!(!is_gone(&tabs, "t1"));
    }

    #[test]
    fn tab_keys_go_around_the_session_and_leave_a_closed_tab() {
        let tabs: Vec<_> = ["a", "b", "c"].map(|id| SessionTab::new(id, id, "")).into();
        let next = |watched, forward| neighbor(&tabs, watched, forward).unwrap().id.as_str();
        assert_eq!((next("a", true), next("c", true)), ("b", "a"));
        assert_eq!((next("b", false), next("a", false)), ("a", "c"));
        assert_eq!((next("gone", true), next("gone", false)), ("a", "c"));
        assert_eq!(neighbor(&tabs[..1], "a", true), Some(&tabs[0]));
        assert_eq!(neighbor(&[], "a", true), None);
    }

    #[test]
    fn reads_slow_down_while_the_service_is_away_and_recover_at_once() {
        let waits = std::iter::successors(Some(POLL), |last| Some(next_poll(*last, false)));
        let seconds: Vec<_> = waits.take(6).map(|wait| wait.as_secs()).collect();
        assert_eq!(seconds, [1, 2, 4, 8, 8, 8]);
        assert_eq!(next_poll(MAX_POLL, true), POLL);
    }

    /// The tabs stay listed after the watch ended, so nobody asked for it.
    #[cfg(unix)]
    #[tokio::test]
    async fn after_a_refused_sign_in_the_tabs_ask_nobody() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log");
        let refuses = format!(
            "echo >> '{}'; echo 'debug1: SSH2_MSG_SERVICE_ACCEPT received' >&2; exit 255",
            log.display()
        );
        let server = clast_browser_sdk::RemoteEndpoint::new("devbox").unwrap();
        let server = server.with_ssh("/bin/sh", ["-c", &refuses]);
        let (updates, listed) = watch::channel(None);
        let polling = tokio::spawn(poll_tabs(server.into(), "w1".into(), updates));
        let starts = || std::fs::read_to_string(&log).map_or(0, |log| log.lines().count());
        let asks = async {
            while starts() == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        let asked = timeout(Duration::from_secs(10), asks).await;
        asked.expect("it asks once");
        // It reads the tabs of a server that is off every one to eight seconds.
        tokio::time::sleep(Duration::from_secs(4)).await;
        assert_eq!(starts(), 1);
        drop(listed);
        let ended = timeout(Duration::from_secs(10), polling).await;
        ended.expect("it ends with the window").unwrap();
    }
}
