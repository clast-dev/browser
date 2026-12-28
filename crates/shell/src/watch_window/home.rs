//! The window's start screen: the shared view of the agents' sessions, those
//! that wait for the person first. Choosing one watches it.

use std::io::ErrorKind;
use std::rc::Rc;
use std::time::{Duration, Instant};

use clast_browser_os::local;
use clast_browser_sdk::{Client, Endpoint, Error, SessionInfo, Stats, Tab};
use gpui::{
    Context, Entity, FocusHandle, KeyDownEvent, Modifiers, SharedString, Subscription, SvgRenderer,
    Task, Window, div, prelude::*,
};
use gpui_component::{
    Sizable as _,
    button::{Button, ButtonVariants as _},
};
use tokio::sync::mpsc;
use tokio::time::timeout;

use super::history::HistoryWindow;
use super::own;
use super::own_window::OwnWindow;
use super::settings::{Back, SettingsWindow};
use super::strip::next_poll;
use super::usage::UsageWindow;
use super::{Link, WatchWindow, connect_driver, hint, replace_view};
use crate::sessions::{Change, POLL_EVERY, SessionKey, lost};
use crate::ui::sessions::{Layout, SessionsEvent, SessionsView};
use crate::ui::{RAW_KEYS, theme};
use crate::usage::sample_stats;
use crate::watched_input::connection_message;

pub(super) const NOT_RUNNING: &str =
    "The browser service is not running. It starts when an agent needs it.";
pub(super) const OTHER_STATE_DIR: &str = "The files of this browser service are not where this window looks. Quit Clast Browser and start it again with CLAST_BROWSER_STATE_DIR set to the service's state directory.";
pub(super) const NO_ANSWER: &str = "The browser service does not answer.";
const LOST: &str = "The connection to the browser service was lost.";
const RECONNECTED: &str = "The connection to the browser service was lost. Try again.";

/// How long the service may take for its stats or one change.
const ANSWER_WITHIN: Duration = Duration::from_secs(5);

/// Why there is no list, for the person.
pub(super) fn failure(error: &Error, endpoint: &Endpoint) -> String {
    let no_token = || {
        let dir = endpoint.state_dir.as_ref();
        dir.is_some_and(|dir| !dir.join("owner-token").exists())
    };
    let stopped = matches!(error, Error::Io(error) if matches!(
        error.kind(),
        ErrorKind::ConnectionRefused | ErrorKind::NotFound
    ));
    match error {
        // A service writes its token before it listens: look again after it
        // answered, as it may just have started.
        _ if no_token() && local::answers(&endpoint.socket) && no_token() => OTHER_STATE_DIR.into(),
        // A service that never ran has written no owner token either.
        _ if stopped || no_token() => NOT_RUNNING.into(),
        // The next poll says more.
        _ if lost(error) => LOST.into(),
        _ => connection_message(error).map_or_else(|| error.to_string(), str::to_owned),
    }
}

/// The sessions, or for the person why there is no list.
type Listing = Result<Vec<SessionInfo>, String>;

/// Numbers the connections to the service. A session's id means the same
/// session only on the connection that listed it: a restarted service gives
/// the ids to others.
type Connection = u64;

enum Update {
    /// The sessions, from this connection.
    Listed(Connection, Listing),
    /// What the sessions cost, and when that was read; `None` when the
    /// service did not say.
    Stats(Option<(Stats, Instant)>),
    /// The service's answer to a change, with why it refused.
    Changed(Change, Option<String>),
}

/// Reads the sessions while the start screen is open, and asks the service
/// for the person's changes in their order. It starts no service; one from
/// `install-service` starts on the connection. A change asked for before the
/// screen went still reaches the service.
async fn serve_sessions(
    endpoint: Endpoint,
    mut asked: mpsc::UnboundedReceiver<(Connection, Change)>,
    updates: mpsc::UnboundedSender<Update>,
) {
    let mut client: Option<Client> = None;
    let mut connection = 0;
    let mut wait = Duration::ZERO;
    let mut slow = false;
    let mut last = None;
    loop {
        tokio::select! {
            biased;
            ask = asked.recv() => {
                let Some((from, change)) = ask else { return };
                let error = match client.as_mut().filter(|_| from == connection) {
                    None => Some(RECONNECTED.into()),
                    Some(open) => match timeout(ANSWER_WITHIN, change.run(open)).await {
                        Ok(done) => done.err(),
                        Err(_) => {
                            // Its answer may still come, on this connection.
                            client = None;
                            Some(NO_ANSWER.into())
                        }
                    },
                };
                updates.send(Update::Changed(change, error)).ok();
                wait = Duration::ZERO;
                continue;
            }
            () = tokio::time::sleep(wait) => {}
        }
        connection += Connection::from(client.is_none());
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
            Ok(Ok(sessions)) => Ok(sessions),
            Ok(Err(error)) => {
                client = None;
                Err(failure(&error, &endpoint))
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
        let listed = Some((connection, listing));
        // While there is no list, the number says nothing.
        let same = match (&last, &listed) {
            (Some((_, Err(before))), Some((_, Err(now)))) => before == now,
            (last, listed) => last == listed,
        };
        if !same && let Some((connection, listing)) = listed.clone() {
            updates.send(Update::Listed(connection, listing)).ok();
            last = listed;
        }
    }
}

/// Reads what the sessions cost while the start screen is open.
async fn poll_stats(endpoint: Endpoint, updates: mpsc::UnboundedSender<Update>) {
    let mut ticks = tokio::time::interval(POLL_EVERY);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        ticks.tick().await;
        let read = tokio::select! {
            () = updates.closed() => return,
            read = timeout(ANSWER_WITHIN, sample_stats(&endpoint, None)) => read,
        };
        let stats = read.ok().and_then(Result::ok);
        let stats = stats.map(|(stats, reading)| (stats, reading.at));
        updates.send(Update::Stats(stats)).ok();
    }
}

pub(super) struct HomeWindow {
    focus: FocusHandle,
    endpoint: Endpoint,
    tasks: tokio::runtime::Handle,
    svg: SvgRenderer,
    view: Entity<SessionsView>,
    asks: mpsc::UnboundedSender<(Connection, Change)>,
    /// The connection the shown sessions come from.
    connection: Connection,
    /// What to say in place of the sessions.
    message: Option<SharedString>,
    /// Why the last change did not happen.
    refused: Option<SharedString>,
    _events: Subscription,
    _listener: Task<()>,
}

impl HomeWindow {
    /// `left` is the session the person comes back from. The list marks it
    /// and the keys go on from it.
    pub(super) fn new(
        endpoint: Endpoint,
        tasks: tokio::runtime::Handle,
        svg: SvgRenderer,
        left: Option<SessionKey>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        window.set_window_title("Clast Browser");
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        let view = cx.new(|_| {
            let mut view = SessionsView::new(Layout::Page);
            view.selected = left;
            view.hint = Rc::new(|text, _, window, cx| hint(text.to_owned().into(), window, cx));
            view
        });
        let events = cx.subscribe_in(&view, window, |home, _, event, window, cx| match event {
            // Only a section has the header with these.
            SessionsEvent::Toggle | SessionsEvent::AddServer => {}
            SessionsEvent::Watch { session, tab, .. } => home.watch(session, tab, window, cx),
            SessionsEvent::Ask(change) => {
                home.refused = None;
                home.asks.send((home.connection, change.clone())).ok();
                cx.notify();
            }
        });
        let (updates, mut updated) = mpsc::unbounded_channel();
        let (asks, asked) = mpsc::unbounded_channel();
        tasks.spawn(poll_stats(endpoint.clone(), updates.clone()));
        tasks.spawn(serve_sessions(endpoint.clone(), asked, updates));
        let listener = cx.spawn(async move |this, cx| {
            while let Some(update) = updated.recv().await {
                if this.update(cx, |home, cx| home.take(update, cx)).is_err() {
                    break;
                }
            }
        });
        Self {
            focus,
            endpoint,
            tasks,
            svg,
            view,
            asks,
            connection: 0,
            message: Some("Connecting…".into()),
            refused: None,
            _events: events,
            _listener: listener,
        }
    }

    fn take(&mut self, update: Update, cx: &mut Context<Self>) {
        match update {
            Update::Listed(connection, listing) => {
                let (sessions, message) = match listing {
                    Ok(mut sessions) => {
                        sessions.retain(|session| !own::is_own(session));
                        (Some(sessions), None)
                    }
                    Err(message) => (None, Some(message.into())),
                };
                if message.is_some() {
                    // The message says why nothing works now.
                    self.refused = None;
                }
                self.message = message;
                let before = std::mem::replace(&mut self.connection, connection);
                self.view.update(cx, |view, cx| {
                    // Stats read while the first one opened stay.
                    if before != 0 && before != connection {
                        view.disconnect(cx);
                    }
                    view.acts = sessions.is_some();
                    view.set_list(sessions, cx);
                });
                cx.notify();
            }
            Update::Stats(stats) => self.view.update(cx, |view, cx| {
                view.show_stats(stats.map(|(stats, at)| (Rc::new(stats), at)), cx);
            }),
            Update::Changed(change, None) => self.view.update(cx, |view, cx| {
                view.done(&change);
                cx.notify();
            }),
            Update::Changed(change, Some(error)) => {
                self.view.update(cx, |view, cx| view.failed(&change, cx));
                self.refused = Some(error.into());
                cx.notify();
            }
        }
    }

    /// Tab and the arrows choose a session, Enter and Space watch it, Delete
    /// ends it, R revives it and Ctrl+Z takes the last end back. Ctrl+T opens
    /// a tab of the person's own.
    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let modifiers = event.keystroke.modifiers;
        let control = modifiers == Modifiers::control();
        let view = self.view.clone();
        match event.keystroke.key.as_str() {
            "tab" => view.update(cx, |view, cx| view.step(!modifiers.shift, cx)),
            "down" => view.update(cx, |view, cx| view.step(true, cx)),
            "up" => view.update(cx, |view, cx| view.step(false, cx)),
            "h" | "u" | "z" | "," | "t" if control && event.is_held => {}
            "," if control => self.show_settings(window, cx),
            "t" if control => self.show_own_tabs(true, window, cx),
            "h" if control => self.show_history(true, window, cx),
            "u" if control => self.show_usage(window, cx),
            "z" if control => view.update(cx, |view, cx| view.undo_last(cx)),
            "enter" | "space" if !event.is_held => {
                view.update(cx, |view, cx| view.watch_selected(cx));
            }
            "delete" | "r" if event.is_held || modifiers.modified() => return,
            "delete" => view.update(cx, |view, cx| view.end_selected(cx)),
            "r" => view.update(cx, |view, cx| view.revive_selected(cx)),
            _ => return,
        }
        cx.stop_propagation();
    }

    fn show_own_tabs(&self, new_tab: bool, window: &mut Window, cx: &mut Context<Self>) {
        let (endpoint, tasks) = (self.endpoint.clone(), self.tasks.clone());
        let svg = self.svg.clone();
        replace_view(window, cx, |window, cx| {
            OwnWindow::new(endpoint, tasks, svg, new_tab, window, cx)
        });
    }

    fn show_history(&self, by_keys: bool, window: &mut Window, cx: &mut Context<Self>) {
        let (endpoint, tasks) = (self.endpoint.clone(), self.tasks.clone());
        let (svg, selected) = (self.svg.clone(), self.view.read(cx).selected.clone());
        replace_view(window, cx, |window, cx| {
            HistoryWindow::new(endpoint, tasks, svg, selected, by_keys, window, cx)
        });
    }

    fn show_usage(&self, window: &mut Window, cx: &mut Context<Self>) {
        let (endpoint, tasks) = (self.endpoint.clone(), self.tasks.clone());
        let (svg, selected) = (self.svg.clone(), self.view.read(cx).selected.clone());
        replace_view(window, cx, |window, cx| {
            UsageWindow::new(endpoint, tasks, svg, selected, window, cx)
        });
    }

    fn show_settings(&self, window: &mut Window, cx: &mut Context<Self>) {
        // A service reached without its files has no settings to change here.
        let Some(state_dir) = self.endpoint.state_dir.clone() else {
            return;
        };
        let (endpoint, tasks) = (self.endpoint.clone(), self.tasks.clone());
        let (svg, selected) = (self.svg.clone(), self.view.read(cx).selected.clone());
        replace_view(window, cx, |window, cx| {
            let back = Back::Sessions(selected);
            SettingsWindow::new(endpoint, state_dir, tasks, svg, back, window, cx)
        });
    }

    fn watch(&self, session: &SessionKey, tab: &Tab, window: &mut Window, cx: &mut Context<Self>) {
        let link = Link {
            endpoint: self.endpoint.clone(),
            session: session.id.clone(),
            created_ms: Some(session.created_ms),
            own: false,
            tasks: self.tasks.clone(),
            svg: self.svg.clone(),
        };
        let tab = tab.clone();
        replace_view(window, cx, |window, cx| {
            WatchWindow::new(link, tab, window, cx)
        });
    }
}

impl Render for HomeWindow {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let button = |id: &'static str, label: &'static str| {
            Button::new(id).ghost().small().label(label).flex_shrink_0()
        };
        let line = |text: &SharedString| {
            div()
                .flex_none()
                .px(theme::ui(12.))
                .py(theme::ui(8.))
                .child(text.clone())
        };
        let refused = self.refused.as_ref();
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(theme::BG)
            .text_color(theme::FG)
            .text_size(theme::ui(theme::TEXT_SM))
            .key_context(RAW_KEYS)
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::key_down))
            .child(
                div()
                    .flex_none()
                    .min_h(theme::ui(44.))
                    .px(theme::ui(12.))
                    .flex()
                    .items_center()
                    .gap_1()
                    .border_b_1()
                    .border_color(theme::LINE)
                    .child(
                        div()
                            .flex_1()
                            .text_color(theme::FG_3)
                            .child("Agent sessions"),
                    )
                    .child(button("own-tabs", "Your tabs").on_click(
                        cx.listener(|home, _, window, cx| home.show_own_tabs(false, window, cx)),
                    ))
                    .child(
                        button("usage", "Usage").on_click(
                            cx.listener(|home, _, window, cx| home.show_usage(window, cx)),
                        ),
                    )
                    .child(button("history", "History").on_click(
                        cx.listener(|home, _, window, cx| home.show_history(false, window, cx)),
                    ))
                    .when(self.endpoint.state_dir.is_some(), |strip| {
                        strip.child(button("settings", "Settings").on_click(
                            cx.listener(|home, _, window, cx| home.show_settings(window, cx)),
                        ))
                    }),
            )
            .children(refused.map(|error| line(error).text_color(theme::NEGATIVE)))
            .map(|home| match &self.message {
                Some(message) => home.child(line(message).text_color(theme::FG_3)),
                None => home.child(div().flex_1().min_h_0().child(self.view.clone())),
            })
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use gpui::{Keystroke, TestAppContext, VisualTestContext, point, px, size};
    use gpui_component::Root;

    use super::super::shown;
    use super::*;

    fn endpoint(state: &Path) -> Endpoint {
        Endpoint {
            socket: state.join("none"),
            state_dir: Some(state.to_owned()),
            token: None,
            host_token: None,
        }
    }

    #[test]
    fn a_service_that_does_not_run_is_told_apart_from_one_that_fails() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = endpoint(dir.path());
        let missing = Error::Protocol("no owner token".into());
        assert_eq!(failure(&missing, &endpoint), NOT_RUNNING);
        std::fs::write(dir.path().join("owner-token"), "t").unwrap();
        assert_eq!(failure(&missing, &endpoint), missing.to_string());
        let refused = Error::Io(ErrorKind::ConnectionRefused.into());
        assert_eq!(failure(&refused, &endpoint), NOT_RUNNING);
        let broken = Error::Io(ErrorKind::BrokenPipe.into());
        assert_eq!(failure(&broken, &endpoint), LOST);
        let taken = std::io::Error::new(ErrorKind::PermissionDenied, "another account listens");
        let told = failure(&Error::Io(taken), &endpoint);
        assert!(told.contains("another account listens"), "{told}");
    }

    #[tokio::test]
    async fn a_service_with_another_state_directory_is_told_apart_from_none() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = endpoint(dir.path());
        let missing = endpoint.list_sessions().await.unwrap_err();
        assert_eq!(failure(&missing, &endpoint), NOT_RUNNING);
        let service = local::listen(&endpoint.socket).unwrap();
        assert_eq!(failure(&missing, &endpoint), OTHER_STATE_DIR);
        drop(service);
        assert_eq!(failure(&missing, &endpoint), NOT_RUNNING);
    }

    /// The start screen as the person comes back from watching `w1`, and
    /// what the service lists: `w1` alone.
    fn open(
        cx: &mut TestAppContext,
    ) -> (Entity<HomeWindow>, Vec<SessionInfo>, &mut VisualTestContext) {
        cx.update(crate::ui::init);
        let state = tempfile::tempdir().unwrap();
        // Nothing drives the runtime, so the service never answers.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let endpoint = endpoint(state.path());
        let svg = cx.update(|cx| cx.svg_renderer());
        let mut home = None;
        let (_, window) = cx.add_window_view(|window, cx| {
            let tasks = runtime.handle().clone();
            let left = Some(SessionKey {
                id: "w1".into(),
                created_ms: 0,
            });
            let view = cx.new(|cx| HomeWindow::new(endpoint, tasks, svg, left, window, cx));
            home = Some(view.clone());
            Root::new(view, window, cx)
        });
        // Dropping it here would end tasks of the window still open.
        std::mem::forget(runtime);
        let sessions = serde_json::from_value(serde_json::json!([{
            "id": "w1", "created_ms": 0, "agents": 1, "tabs": 1, "provenance": "explicit",
            "state": "active", "engine": "chromium", "mode": "headless", "open_tabs": ["t1"],
        }]))
        .unwrap();
        (home.unwrap(), sessions, window)
    }

    #[gpui::test]
    fn the_keys_end_a_session_take_it_back_and_watch_it(cx: &mut TestAppContext) {
        let (home, sessions, cx) = open(cx);
        let (asks, mut asked) = mpsc::unbounded_channel();
        home.update(cx, |home, cx| {
            home.asks = asks;
            home.take(Update::Listed(3, Ok(sessions.clone())), cx);
        });
        let press = |cx: &mut VisualTestContext, keys: &'static str| {
            cx.simulate_event(KeyDownEvent {
                keystroke: Keystroke::parse(keys).unwrap(),
                is_held: false,
                prefer_character_input: false,
            });
            cx.run_until_parked();
        };
        press(cx, "delete");
        assert_eq!(asked.try_recv().unwrap(), (3, Change::End("w1".into())));
        press(cx, "ctrl-z");
        let undo = (3, Change::CancelEnd("w1".into()));
        assert_eq!(asked.try_recv().unwrap(), undo);

        let refused = || Update::Changed(Change::CancelEnd("w1".into()), Some("busy".into()));
        home.update(cx, |home, cx| {
            home.take(refused(), cx);
            home.take(Update::Listed(3, Err("gone".into())), cx);
            assert!(home.refused.is_none(), "one line says what is wrong");
            home.take(Update::Listed(3, Ok(sessions.clone())), cx);
            home.take(refused(), cx);
            assert_eq!(home.refused.as_deref(), Some("busy"));
        });
        press(cx, "ctrl-z");
        assert_eq!(asked.try_recv().unwrap(), undo);
        home.update(cx, |home, _| assert!(home.refused.is_none()));

        // The service restarted: what was hidden is another session now.
        press(cx, "delete");
        assert_eq!(asked.try_recv().unwrap(), (3, Change::End("w1".into())));
        let mut others = sessions;
        others[0].created_ms = 1;
        home.update(cx, |home, cx| {
            home.take(Update::Listed(4, Ok(others)), cx);
        });
        press(cx, "ctrl-z");
        press(cx, "delete");
        assert!(asked.try_recv().is_err(), "nothing of it ends or is chosen");
        press(cx, "down");
        press(cx, "delete");
        assert_eq!(asked.try_recv().unwrap(), (4, Change::End("w1".into())));
        press(cx, "ctrl-z");
        asked.try_recv().unwrap();

        press(cx, "enter");
        cx.update(|window, cx| {
            let root = window.root::<Root>().flatten().unwrap();
            assert!(shown::<WatchWindow>(root.into(), cx).is_some());
        });
    }

    #[gpui::test]
    fn a_tooltip_stays_inside_the_smallest_window(cx: &mut TestAppContext) {
        let (home, sessions, window) = open(cx);
        home.update(window, |home, cx| {
            home.take(Update::Listed(1, Ok(sessions)), cx);
        });
        let view = home.read_with(window, |home, _| home.view.clone());
        // The most lines a card of many tabs could have.
        let hint = view.read_with(window, |view, _| view.hint.clone());
        let lines = "A line of the card that is wider than the window is\n".repeat(40);
        view.update(window, |view, cx| {
            view.hint = Rc::new(move |_, _, window, cx| hint(&lines, None, window, cx));
            cx.notify();
        });
        let states = [
            (150, 260., 1.),
            (90, 432., 1.),
            (90, 432., 1.25),
            (80, 260., 2.),
        ];
        for (percent, height, scale) in states {
            window.update(|_, cx| theme::set_interface_size(percent, cx));
            window.simulate_scale_factor_change(scale);
            window.simulate_resize(size(px(420.), px(height)));
            window.simulate_mouse_move(point(px(1.), px(1.)), None, Modifiers::none());
            window.run_until_parked();
            let row = window.debug_bounds("session-w1").unwrap();
            window.simulate_mouse_move(row.center(), None, Modifiers::none());
            window.executor().advance_clock(Duration::from_secs(1));
            window.run_until_parked();
            let text = window.debug_bounds("hint").unwrap();
            // The tooltip has a margin, a padding and a border around it,
            // less what rounding takes.
            let around = theme::ui(13.) * 0.875;
            let bottom = px(height) - around;
            assert!(
                text.left() > px(0.) && text.right() < px(420.) - around,
                "{text:?}"
            );
            assert!(
                text.top() >= around && text.bottom() <= bottom,
                "{percent}: {text:?}"
            );
        }
    }
}
