//! The window's start screen: the agents' sessions, those that wait for the
//! person first. Choosing one watches it.

use std::{
    io::ErrorKind,
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use clast_browser_sdk::{BrowserMode, Endpoint, Error, SessionInfo, Tab};
use gpui::{
    Context, FocusHandle, KeyDownEvent, Modifiers, ScrollHandle, SharedString, SvgRenderer, Task,
    Window, div, prelude::*, px, rgb,
};
use tokio::sync::watch;
use tokio::time::timeout;

use super::history::HistoryWindow;
use super::strip::{canonical, clean, cut, next_poll};
use super::usage::UsageWindow;
use super::{Link, REM, WatchWindow, connect_driver, replace_view, scrollbar};
use crate::sessions::groups;
use crate::status::reason;
use crate::ui::RAW_KEYS;
use crate::watched_input::connection_message;

/// Longer texts an agent wrote end in an ellipsis.
const MAX_TEXT: usize = 200;

const NOT_RUNNING: &str = "The browser service is not running. It starts when an agent needs it.";
pub(super) const NO_ANSWER: &str = "The browser service does not answer.";
const NO_SESSIONS: &str = "No sessions yet. An agent's session shows here once it starts.";

/// One session as the list shows it.
#[derive(Clone, Debug, PartialEq)]
struct Entry {
    id: String,
    color: u32,
    glyph: String,
    label: String,
    detail: String,
    /// What the session's agent asks the person for.
    needs: Vec<String>,
    /// The tab to watch: the first one that needs the person, else the one
    /// opened last. A session without one cannot be watched.
    tab: Option<String>,
}

/// The sessions, those that need the person first.
fn entries(sessions: &[SessionInfo], now_ms: u64) -> Vec<Entry> {
    let groups = groups(sessions, now_ms, &[]);
    let mut entries: Vec<_> = groups
        .active
        .into_iter()
        .chain(groups.settled)
        .map(|row| {
            let session = sessions.iter().find(|session| session.id == row.id);
            let requests = session.map_or(&[][..], |session| &session.human_requests);
            let asked = requests.iter().map(|request| canonical(&request.tab));
            // The Mac's sidebar leaves out settled sessions. Watching one
            // loads its tab again.
            let watchable = session
                .filter(|session| session.mode == Some(BrowserMode::Headless))
                .map_or(&row.watchable, |session| &session.open_tabs);
            let watchable: Vec<_> = watchable.iter().map(|tab| canonical(tab)).collect();
            Entry {
                tab: asked
                    .into_iter()
                    .find(|tab| watchable.contains(tab))
                    .or_else(|| watchable.last().cloned()),
                needs: requests
                    .iter()
                    .map(|request| {
                        let detail = clean(request.detail.as_deref().unwrap_or_default());
                        let needs = format!("Needs you: {}", reason(request.reason));
                        match detail.as_str() {
                            "" => needs,
                            detail => format!("{needs} — {}", cut(detail, MAX_TEXT)),
                        }
                    })
                    .collect(),
                detail: match watchable.is_empty() {
                    true => format!("{} · {} · nothing to watch", row.engine, row.detail()),
                    false => format!("{} · {}", row.engine, row.detail()),
                },
                label: cut(&clean(&row.label), MAX_TEXT),
                id: row.id,
                color: row.color,
                glyph: row.glyph,
            }
        })
        .collect();
    entries.sort_by_key(|entry| entry.needs.is_empty());
    entries
}

/// The place of the session the keys go to from `selected`: the next or the
/// previous one with a tab to watch, around the ends.
fn neighbor(entries: &[Entry], selected: Option<&str>, forward: bool) -> Option<usize> {
    let places: Vec<_> = (0..entries.len())
        .filter(|&place| entries[place].tab.is_some())
        .collect();
    let last = places.len().checked_sub(1)?;
    let at = places
        .iter()
        .position(|&place| Some(entries[place].id.as_str()) == selected);
    let next = match (at, forward) {
        (Some(at), true) if at < last => at + 1,
        (_, true) => 0,
        (Some(at), false) if at > 0 => at - 1,
        (_, false) => last,
    };
    Some(places[next])
}

/// Why there is no list, for the person.
pub(super) fn failure(error: &Error, state_dir: Option<&Path>) -> String {
    // A service that never ran has written no owner token either.
    let never_ran = state_dir.is_some_and(|dir| !dir.join("owner-token").exists());
    let stopped = matches!(error, Error::Io(error) if matches!(
        error.kind(),
        ErrorKind::ConnectionRefused | ErrorKind::NotFound
    ));
    if never_ran || stopped {
        NOT_RUNNING.into()
    } else {
        connection_message(error).map_or_else(|| error.to_string(), str::to_owned)
    }
}

type Listing = Result<Vec<Entry>, String>;

/// Reads the sessions while the start screen is open. It starts no service;
/// one from `install-service` starts on the connection. `None` until the
/// first answer.
async fn poll_sessions(endpoint: Endpoint, updates: watch::Sender<Option<Listing>>) {
    let mut client = None;
    let mut wait = Duration::ZERO;
    let mut slow = false;
    loop {
        tokio::select! {
            () = updates.closed() => return,
            () = tokio::time::sleep(wait) => {}
        }
        let listed = timeout(Duration::from_secs(3), async {
            connect_driver(&mut client, &endpoint)
                .await?
                .browser()
                .list_sessions()
                .await
        })
        .await;
        wait = next_poll(wait, matches!(listed, Ok(Ok(_))));
        let listing = match listed {
            Ok(Ok(sessions)) => {
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |now| now.as_millis() as u64);
                Ok(entries(&sessions, now))
            }
            Ok(Err(error)) => {
                client = None;
                Err(failure(&error, endpoint.state_dir.as_deref()))
            }
            Err(_) => {
                client = None;
                // One slow answer, as while a browser starts, keeps the list.
                if !std::mem::replace(&mut slow, true) {
                    continue;
                }
                Err(NO_ANSWER.into())
            }
        };
        slow = false;
        updates.send_if_modified(|current| {
            let changed = current.as_ref() != Some(&listing);
            if changed {
                *current = Some(listing);
            }
            changed
        });
    }
}

pub(super) struct HomeWindow {
    focus: FocusHandle,
    endpoint: Endpoint,
    tasks: tokio::runtime::Handle,
    svg: SvgRenderer,
    listing: Option<Listing>,
    /// The session the keys chose, at first the one just left.
    selected: Option<String>,
    scroll: ScrollHandle,
    _listener: Task<()>,
}

impl HomeWindow {
    /// `left` is the session the person comes back from. The list marks it
    /// and the keys go on from it.
    pub(super) fn new(
        endpoint: Endpoint,
        tasks: tokio::runtime::Handle,
        svg: SvgRenderer,
        left: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        window.set_window_title("Clast Browser");
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        let (listed, mut updates) = watch::channel(None);
        tasks.spawn(poll_sessions(endpoint.clone(), listed));
        let listener = cx.spawn_in(window, async move |this, window| {
            while updates.changed().await.is_ok() {
                let listing = updates.borrow_and_update().clone();
                let shown = this.update_in(window, |view, _, cx| {
                    let before = view.selected_place();
                    view.listing = listing;
                    // The chosen session stays in view when the order changes.
                    if let Some(place) = view.selected_place()
                        && before != Some(place)
                    {
                        view.scroll.scroll_to_item(place);
                    }
                    cx.notify();
                });
                if shown.is_err() {
                    break;
                }
            }
        });
        Self {
            focus,
            endpoint,
            tasks,
            svg,
            listing: None,
            selected: left,
            scroll: ScrollHandle::new(),
            _listener: listener,
        }
    }

    fn entries(&self) -> &[Entry] {
        match &self.listing {
            Some(Ok(entries)) => entries,
            _ => &[],
        }
    }

    fn selected_place(&self) -> Option<usize> {
        let selected = self.selected.as_ref()?;
        self.entries()
            .iter()
            .position(|entry| entry.id == *selected)
    }

    /// Tab and the arrows choose a session, Enter and Space watch it.
    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let forward = match event.keystroke.key.as_str() {
            "h" if event.keystroke.modifiers == Modifiers::control() => {
                if !event.is_held {
                    self.show_history(true, window, cx);
                }
                return cx.stop_propagation();
            }
            "u" if event.keystroke.modifiers == Modifiers::control() => {
                if !event.is_held {
                    self.show_usage(window, cx);
                }
                return cx.stop_propagation();
            }
            "tab" => !event.keystroke.modifiers.shift,
            "down" => true,
            "up" => false,
            "enter" | "space" if !event.is_held => {
                if let Some(place) = self.selected_place()
                    && let Entry {
                        id, tab: Some(tab), ..
                    } = &self.entries()[place]
                {
                    self.watch(id, tab, window, cx);
                }
                return cx.stop_propagation();
            }
            _ => return,
        };
        if let Some(place) = neighbor(self.entries(), self.selected.as_deref(), forward) {
            self.selected = Some(self.entries()[place].id.clone());
            self.scroll.scroll_to_item(place);
            cx.notify();
        }
        cx.stop_propagation();
    }

    fn show_history(&self, by_keys: bool, window: &mut Window, cx: &mut Context<Self>) {
        let (endpoint, tasks) = (self.endpoint.clone(), self.tasks.clone());
        let (svg, selected) = (self.svg.clone(), self.selected.clone());
        replace_view(window, cx, |window, cx| {
            HistoryWindow::new(endpoint, tasks, svg, selected, by_keys, window, cx)
        });
    }

    fn show_usage(&self, window: &mut Window, cx: &mut Context<Self>) {
        let (endpoint, tasks) = (self.endpoint.clone(), self.tasks.clone());
        let (svg, selected) = (self.svg.clone(), self.selected.clone());
        replace_view(window, cx, |window, cx| {
            UsageWindow::new(endpoint, tasks, svg, selected, window, cx)
        });
    }

    fn watch(&self, session: &str, tab: &str, window: &mut Window, cx: &mut Context<Self>) {
        let link = Link {
            endpoint: self.endpoint.clone(),
            session: session.to_owned(),
            tasks: self.tasks.clone(),
            svg: self.svg.clone(),
        };
        let tab = Tab(tab.to_owned());
        replace_view(window, cx, |window, cx| {
            WatchWindow::new(link, tab, window, cx)
        });
    }

    fn row(&self, entry: &Entry, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let (session, tab) = (entry.id.clone(), entry.tab.clone());
        let selected = self.selected.as_ref() == Some(&entry.id);
        let target = tab.as_deref().unwrap_or_default();
        div()
            // By session and tab, not place: a press whose row moves or gets
            // another tab before the release opens nothing else.
            .id(SharedString::from(format!("session:{}:{target}", entry.id)))
            .flex_none()
            .p_3()
            .gap_3()
            .flex()
            .rounded_md()
            .border_1()
            .border_color(rgb(match (selected, entry.needs.is_empty()) {
                (true, _) => 0xf1f5f9,
                (false, true) => 0x2f3d52,
                (false, false) => 0xe69f00,
            }))
            .bg(rgb(if selected { 0x375d8c } else { 0x1a2433 }))
            .when_some(tab, |row, tab| {
                row.cursor_pointer()
                    .when(!selected, |row| row.hover(|row| row.bg(rgb(0x263346))))
                    .on_click(cx.listener(move |view, _, window, cx| {
                        view.watch(&session, &tab, window, cx);
                    }))
            })
            .child(
                div()
                    .flex_none()
                    .size(px(28.))
                    .rounded_sm()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_sm()
                    .text_color(rgb(0x10151d))
                    .bg(rgb(entry.color))
                    .child(entry.glyph.clone()),
            )
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(div().truncate().child(entry.label.clone()))
                    .child(
                        div()
                            .text_sm()
                            .text_color(rgb(if selected { 0xf1f5f9 } else { 0xa9b8cc }))
                            .child(entry.detail.clone()),
                    )
                    .children(entry.needs.iter().map(|needs| {
                        div()
                            .text_sm()
                            .whitespace_normal()
                            .text_color(rgb(0xffc857))
                            .child(needs.clone())
                    })),
            )
    }
}

impl Render for HomeWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let button = |id: &'static str, label: &'static str| {
            div()
                .id(id)
                .flex_none()
                .px_3()
                .py_1()
                .rounded_sm()
                .bg(rgb(0x465269))
                .cursor_pointer()
                .child(label)
        };
        window.set_rem_size(REM);
        let message = match &self.listing {
            None => Some("Connecting…".to_owned()),
            Some(Err(message)) => Some(message.clone()),
            Some(Ok(entries)) if entries.is_empty() => Some(NO_SESSIONS.to_owned()),
            Some(Ok(_)) => None,
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(0x10151d))
            .text_color(rgb(0xf1f5f9))
            .key_context(RAW_KEYS)
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::key_down))
            .child(
                div()
                    .flex_none()
                    .px_4()
                    .py_3()
                    .flex()
                    .items_center()
                    .bg(rgb(0x263346))
                    .child(div().flex_1().child("Agent sessions"))
                    .gap_2()
                    .child(
                        button("usage", "Usage").on_click(
                            cx.listener(|view, _, window, cx| view.show_usage(window, cx)),
                        ),
                    )
                    .child(button("history", "History").on_click(
                        cx.listener(|view, _, window, cx| view.show_history(false, window, cx)),
                    )),
            )
            .children(message.map(|message| {
                div()
                    .p_4()
                    .text_color(rgb(0xa9b8cc))
                    .whitespace_normal()
                    .child(message)
            }))
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .child(
                        div()
                            .id("sessions")
                            .size_full()
                            .p_4()
                            .gap_2()
                            .flex()
                            .flex_col()
                            .overflow_y_scroll()
                            .track_scroll(&self.scroll)
                            .children(self.entries().iter().map(|entry| self.row(entry, cx))),
                    )
                    .child(scrollbar(self.scroll.clone())),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(id: &str, state: &str, tabs: &[&str], requests: &[(&str, &str)]) -> SessionInfo {
        let requests: Vec<_> = requests
            .iter()
            .map(|(tab, detail)| {
                serde_json::json!({"tab": tab, "request": "h1", "reason": "login",
                                   "detail": detail, "since_ms": 0})
            })
            .collect();
        serde_json::from_value(serde_json::json!({
            "id": id,
            "created_ms": 0,
            "agents": 1,
            "tabs": tabs.len(),
            "provenance": "explicit",
            "state": state,
            "engine": "chromium",
            "mode": "headless",
            "open_tabs": tabs,
            "human_requests": requests,
        }))
        .unwrap()
    }

    #[test]
    fn a_session_that_needs_the_person_comes_first_with_its_tab_and_reason() {
        let sessions = [
            session("w1", "active", &["t1", "t2"], &[]),
            session(
                "w2",
                "active",
                &["t1", "t2"],
                &[("t1", "the\nbank\u{202e}")],
            ),
        ];
        let entries = entries(&sessions, 0);
        assert_eq!(entries[0].id, "w2");
        assert_eq!(entries[0].tab.as_deref(), Some("t1"));
        assert_eq!(entries[0].needs, ["Needs you: sign in — the bank"]);
        assert_eq!(entries[1].tab.as_deref(), Some("t2"), "opened last");
        assert_eq!(entries[1].detail, "Chromium · 2 tabs");
    }

    #[test]
    fn a_settled_session_can_be_watched_and_one_without_tabs_cannot() {
        let sessions = [
            session("w1", "settled", &["t1"], &[]),
            session("w2", "active", &[], &[]),
        ];
        let entries = entries(&sessions, 0);
        let tabs: Vec<_> = entries
            .iter()
            .map(|entry| (entry.id.as_str(), entry.tab.as_deref()))
            .collect();
        assert_eq!(tabs, [("w2", None), ("w1", Some("t1"))]);
        assert_eq!(entries[0].detail, "Chromium · 0 tabs · nothing to watch");
    }

    #[test]
    fn keys_go_around_the_sessions_that_can_be_watched() {
        let sessions = [
            session("w1", "active", &["t1"], &[]),
            session("w2", "active", &[], &[]),
            session("w3", "active", &["t1"], &[]),
        ];
        let entries = entries(&sessions, 0);
        let go = |selected, forward| neighbor(&entries, selected, forward);
        assert_eq!((go(None, true), go(None, false)), (Some(0), Some(2)));
        assert_eq!(
            (go(Some("w1"), true), go(Some("w3"), true)),
            (Some(2), Some(0))
        );
        assert_eq!(
            (go(Some("w3"), false), go(Some("w1"), false)),
            (Some(0), Some(2))
        );
        assert_eq!(go(Some("gone"), true), Some(0));
        assert_eq!(neighbor(&entries[1..2], None, true), None);
    }

    #[test]
    fn a_service_that_does_not_run_is_told_apart_from_one_that_fails() {
        let dir = tempfile::tempdir().unwrap();
        let missing = Error::Protocol("no owner token".into());
        assert_eq!(failure(&missing, Some(dir.path())), NOT_RUNNING);
        std::fs::write(dir.path().join("owner-token"), "t").unwrap();
        assert_eq!(failure(&missing, Some(dir.path())), missing.to_string());
        let refused = Error::Io(ErrorKind::ConnectionRefused.into());
        assert_eq!(failure(&refused, Some(dir.path())), NOT_RUNNING);
    }
}
