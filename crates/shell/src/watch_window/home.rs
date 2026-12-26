//! The window's start screen: the shared view of the agents' sessions, those
//! that wait for the person first. Choosing one watches it.

use std::io::ErrorKind;
use std::path::Path;
use std::rc::Rc;
use std::time::{Duration, Instant};

use clast_browser_sdk::{Endpoint, Error, SessionInfo, Stats, Tab};
use gpui::{
    Context, Entity, FocusHandle, KeyDownEvent, Modifiers, SharedString, Subscription, SvgRenderer,
    Task, Window, div, prelude::*,
};
use gpui_component::{
    Sizable as _,
    button::{Button, ButtonVariants as _},
};
use tokio::sync::{mpsc, watch};
use tokio::time::timeout;

use super::history::HistoryWindow;
use super::strip::next_poll;
use super::usage::UsageWindow;
use super::{Link, WatchWindow, connect_driver, replace_view};
use crate::sessions::{Change, POLL_EVERY};
use crate::ui::sessions::{Layout, SessionsEvent, SessionsView};
use crate::ui::{RAW_KEYS, theme};
use crate::usage::sample_stats;
use crate::watched_input::connection_message;

const NOT_RUNNING: &str = "The browser service is not running. It starts when an agent needs it.";
pub(super) const NO_ANSWER: &str = "The browser service does not answer.";

/// How long the service may take for its stats or one change.
const ANSWER_WITHIN: Duration = Duration::from_secs(5);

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

/// The sessions, or for the person why there is no list.
type Listing = Result<Vec<SessionInfo>, String>;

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
            Ok(Ok(sessions)) => Ok(sessions),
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

enum Update {
    /// What the sessions cost, and when that was read.
    Stats(Stats, Instant),
    /// The service's answer to a change, with why it refused.
    Changed(Change, Option<String>),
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
        if let Ok(Ok((stats, reading))) = read {
            updates.send(Update::Stats(stats, reading.at)).ok();
        }
    }
}

/// Asks the service for the person's changes, one after the other, so an
/// Undo never overtakes its End. A change asked for before the screen went
/// still reaches the service.
async fn change_sessions(
    endpoint: Endpoint,
    mut asked: mpsc::UnboundedReceiver<Change>,
    updates: mpsc::UnboundedSender<Update>,
) {
    while let Some(change) = asked.recv().await {
        let error = match timeout(ANSWER_WITHIN, change.run(&endpoint)).await {
            Ok(done) => done.err(),
            Err(_) => Some(NO_ANSWER.into()),
        };
        updates.send(Update::Changed(change, error)).ok();
    }
}

pub(super) struct HomeWindow {
    focus: FocusHandle,
    endpoint: Endpoint,
    tasks: tokio::runtime::Handle,
    svg: SvgRenderer,
    view: Entity<SessionsView>,
    asks: mpsc::UnboundedSender<Change>,
    /// What to say in place of the sessions.
    message: Option<SharedString>,
    /// Why the last change did not happen.
    refused: Option<SharedString>,
    _events: Subscription,
    _listeners: [Task<()>; 2],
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
        let view = cx.new(|_| {
            let mut view = SessionsView::new(Layout::Page);
            view.selected = left;
            view
        });
        let events = cx.subscribe_in(&view, window, |home, _, event, window, cx| match event {
            // Only a section has the header that toggles it.
            SessionsEvent::Toggle => {}
            SessionsEvent::Watch { session, tab, .. } => home.watch(session, tab, window, cx),
            SessionsEvent::Ask(change) => {
                home.refused = None;
                home.asks.send(change.clone()).ok();
                cx.notify();
            }
        });
        let (listed, mut listings) = watch::channel(None);
        tasks.spawn(poll_sessions(endpoint.clone(), listed));
        let lists = cx.spawn(async move |this, cx| {
            while listings.changed().await.is_ok() {
                let listing = listings.borrow_and_update().clone();
                if let Some(listing) = listing
                    && this.update(cx, |home, cx| home.list(listing, cx)).is_err()
                {
                    break;
                }
            }
        });
        let (updates, mut updated) = mpsc::unbounded_channel();
        let (asks, asked) = mpsc::unbounded_channel();
        tasks.spawn(poll_stats(endpoint.clone(), updates.clone()));
        tasks.spawn(change_sessions(endpoint.clone(), asked, updates));
        let answers = cx.spawn(async move |this, cx| {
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
            message: Some("Connecting…".into()),
            refused: None,
            _events: events,
            _listeners: [lists, answers],
        }
    }

    fn list(&mut self, listing: Listing, cx: &mut Context<Self>) {
        let (sessions, message) = match listing {
            Ok(sessions) => (Some(sessions), None),
            Err(message) => (None, Some(message.into())),
        };
        self.message = message;
        self.view.update(cx, |view, cx| {
            view.acts = sessions.is_some();
            view.set_list(sessions, cx);
        });
        cx.notify();
    }

    fn take(&mut self, update: Update, cx: &mut Context<Self>) {
        match update {
            Update::Stats(stats, at) => self.view.update(cx, |view, cx| {
                view.show_stats(Some((Rc::new(stats), at)), cx);
            }),
            Update::Changed(change, None) => self.view.update(cx, |view, _| view.done(&change)),
            Update::Changed(change, Some(error)) => {
                self.view.update(cx, |view, cx| view.failed(&change, cx));
                self.refused = Some(error.into());
                cx.notify();
            }
        }
    }

    /// Tab and the arrows choose a session, Enter and Space watch it, Delete
    /// ends it, R revives it and Ctrl+Z takes the last end back.
    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let modifiers = event.keystroke.modifiers;
        let control = modifiers == Modifiers::control();
        let view = self.view.clone();
        match event.keystroke.key.as_str() {
            "tab" => view.update(cx, |view, cx| view.step(!modifiers.shift, cx)),
            "down" => view.update(cx, |view, cx| view.step(true, cx)),
            "up" => view.update(cx, |view, cx| view.step(false, cx)),
            "h" | "u" | "z" if control && event.is_held => {}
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

    fn watch(&self, session: &str, tab: &Tab, window: &mut Window, cx: &mut Context<Self>) {
        let link = Link {
            endpoint: self.endpoint.clone(),
            session: session.to_owned(),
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
                    .child(
                        button("usage", "Usage").on_click(
                            cx.listener(|home, _, window, cx| home.show_usage(window, cx)),
                        ),
                    )
                    .child(button("history", "History").on_click(
                        cx.listener(|home, _, window, cx| home.show_history(false, window, cx)),
                    )),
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
    use gpui::{Keystroke, TestAppContext, VisualTestContext};
    use gpui_component::Root;

    use super::super::shown;
    use super::*;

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

    #[gpui::test]
    fn the_keys_end_a_session_take_it_back_and_watch_it(cx: &mut TestAppContext) {
        cx.update(crate::ui::init);
        let state = tempfile::tempdir().unwrap();
        // Nothing drives the runtime, so the service never answers.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let endpoint = Endpoint {
            socket: state.path().join("none"),
            state_dir: Some(state.path().to_owned()),
            token: None,
            host_token: None,
        };
        let svg = cx.update(|cx| cx.svg_renderer());
        let mut home = None;
        let window = cx.add_window(|window, cx| {
            let tasks = runtime.handle().clone();
            let view = cx.new(|cx| HomeWindow::new(endpoint, tasks, svg, None, window, cx));
            home = Some(view.clone());
            Root::new(view, window, cx)
        });
        let home = home.unwrap();
        let cx = &mut VisualTestContext::from_window(window.into(), cx);
        let sessions: Vec<SessionInfo> = serde_json::from_value(serde_json::json!([{
            "id": "w1", "created_ms": 0, "agents": 1, "tabs": 1, "provenance": "explicit",
            "state": "active", "engine": "chromium", "mode": "headless", "open_tabs": ["t1"],
        }]))
        .unwrap();
        let (asks, mut asked) = mpsc::unbounded_channel();
        home.update(cx, |home, cx| {
            home.asks = asks;
            home.list(Ok(sessions), cx);
        });
        let press = |cx: &mut VisualTestContext, keys: &str| {
            cx.simulate_event(KeyDownEvent {
                keystroke: Keystroke::parse(keys).unwrap(),
                is_held: false,
                prefer_character_input: false,
            });
            cx.run_until_parked();
        };
        press(cx, "delete");
        assert!(asked.try_recv().is_err(), "no session is chosen yet");
        press(cx, "down");
        press(cx, "delete");
        assert_eq!(asked.try_recv().unwrap(), Change::End("w1".into()));
        press(cx, "ctrl-z");
        assert_eq!(asked.try_recv().unwrap(), Change::CancelEnd("w1".into()));

        let refused = Update::Changed(Change::CancelEnd("w1".into()), Some("busy".into()));
        home.update(cx, |home, cx| {
            home.take(refused, cx);
            assert_eq!(home.refused.as_deref(), Some("busy"));
        });
        press(cx, "ctrl-z");
        assert_eq!(asked.try_recv().unwrap(), Change::CancelEnd("w1".into()));
        home.update(cx, |home, _| assert!(home.refused.is_none()));

        press(cx, "enter");
        cx.update(|window, cx| {
            let root = window.root::<Root>().flatten().unwrap();
            assert!(shown::<WatchWindow>(root.into(), cx).is_some());
        });
        // Dropping it here would end tasks of the window still open.
        std::mem::forget(runtime);
    }
}
