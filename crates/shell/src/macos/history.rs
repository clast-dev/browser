//! History in the Mac window: opening and closing the shared view, its place
//! in the toolbar and over the page, and its commands to the service.

use clast_browser_sdk::HistoryEntry;
use gpui::{AnyElement, Context, Entity, Subscription, Window, div, prelude::*, px};

use super::{Command, Shell, Update, sidebar, theme};
use crate::history::{self, Change};
use crate::sessions::unix_ms;
use crate::ui::history::{Back, HistoryEvent, HistoryView};

pub(super) enum HistoryReply {
    View,
    Suggestions(tokio::sync::oneshot::Sender<Vec<HistoryEntry>>),
}

/// Answers one History command on the connection to the service: makes
/// `change`, reads the history for `text` and hands it to `reply`. `false`
/// once the window is gone.
pub(super) async fn answer(
    endpoint: &clast_browser_sdk::Endpoint,
    change: Change,
    text: Option<String>,
    reply: HistoryReply,
    updates: &tokio::sync::mpsc::Sender<Update>,
) -> bool {
    if matches!(&reply, HistoryReply::Suggestions(reply) if reply.is_closed()) {
        return true;
    }
    let entries = history::change(endpoint, change, text.as_deref())
        .await
        .map_err(|error| error.to_string());
    match reply {
        HistoryReply::View => updates.send(Update::History(entries)).await.is_ok(),
        HistoryReply::Suggestions(reply) => {
            let _ = reply.send(entries.unwrap_or_default());
            true
        }
    }
}

pub(super) struct HistoryUi {
    pub(super) view: Entity<HistoryView>,
    _subscription: Subscription,
}

impl Shell {
    pub fn history_open(&self) -> bool {
        self.history.is_some()
    }

    #[cfg(test)]
    pub(super) fn history_view(&self) -> Option<&Entity<HistoryView>> {
        self.history.as_ref().map(|ui| &ui.view)
    }

    /// Opens the History view, or closes it when it is open.
    pub fn toggle_history(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.history.take().is_some() {
            cx.notify();
            return;
        }
        self.dismiss_address_suggestions(cx);
        self.usage.open = false;
        self.stop_watching(cx);
        self.take_keys(window, cx);
        self.settings = None;
        let back = Back {
            label: "Back to tabs",
            shortcut: "⌘Y",
        };
        let view = cx.new(|cx| HistoryView::new(back, window, cx));
        let subscription =
            cx.subscribe_in(&view, window, |shell, _, event, window, cx| match event {
                HistoryEvent::Ask(change, text) => {
                    shell.ask_history(change.clone(), text.clone(), cx);
                }
                HistoryEvent::Close => shell.toggle_history(window, cx),
            });
        self.history = Some(HistoryUi {
            view,
            _subscription: subscription,
        });
        self.refresh_history(cx);
        cx.notify();
    }

    /// Closes the History view, if it is open, and keeps the shortcuts.
    pub(super) fn leave_history(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.history_open() {
            self.take_keys(window, cx);
            self.toggle_history(window, cx);
        }
    }

    /// Reads the list again for the current search; nothing while closed.
    pub(super) fn refresh_history(&mut self, cx: &mut Context<Self>) {
        if let Some(ui) = &self.history {
            ui.view.update(cx, |view, cx| view.ask(Change::None, cx));
        }
    }

    fn ask_history(&mut self, change: Change, text: Option<String>, cx: &mut Context<Self>) {
        if let Change::Clear(since) = change
            && let Some(dir) = &self.preferences
            && let Err(error) = crate::search_engines::forget_found(dir, since, unix_ms())
        {
            self.error = Some(error);
        }
        self.send(
            Command::History {
                change,
                text,
                reply: HistoryReply::View,
            },
            cx,
        );
    }

    /// Hands the view its list, or says what failed.
    pub(super) fn set_history(
        &mut self,
        entries: Result<Vec<HistoryEntry>, String>,
        cx: &mut Context<Self>,
    ) {
        let Some(ui) = &self.history else {
            return;
        };
        ui.view
            .update(cx, |view, cx| view.show(entries.as_deref().ok(), cx));
        if let Err(error) = entries {
            self.error = Some(format!("History: {error}"));
        }
        cx.notify();
    }

    /// The header strip in place of the address bar, with the view's
    /// controls.
    pub(super) fn history_header(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let Some(ui) = &self.history else {
            return div().into_any_element();
        };
        let ready = self.can_act();
        let toolbar = ui.view.update(cx, |view, cx| {
            view.ready = ready;
            view.toolbar(false, cx).into_any_element()
        });
        self.window_drag_area("history-toolbar", cx)
            .h(theme::ui(sidebar::TOOLBAR_HEIGHT))
            .flex()
            .items_center()
            .gap(theme::ui(8.))
            .pl(px(10.
                + (sidebar::TRAFFIC_LIGHTS_END - self.sidebar_width())
                    .max(0.)))
            .pr(theme::ui(12.))
            .border_b_1()
            .border_color(theme::LINE)
            .child(self.sidebar_button(cx))
            .child(toolbar)
            .into_any_element()
    }

    /// The entries, over the hidden page.
    pub(super) fn history_page(&self) -> AnyElement {
        div()
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .children(self.history.as_ref().map(|ui| ui.view.clone()))
            .into_any_element()
    }
}

#[cfg(test)]
#[allow(dead_code, reason = "the tests use one of its starts")]
#[path = "../../tests/support/daemon.rs"]
mod daemon;

#[cfg(test)]
mod tests {
    use clast_browser_sdk::Endpoint;
    use gpui::{TestAppContext, WindowHandle};
    use tokio::sync::mpsc;

    use super::daemon;
    use super::*;
    use crate::Frame;
    use crate::history::{Range, Row};

    const MINUTE: u64 = 60_000;
    const DAY: u64 = 24 * 60 * MINUTE;

    /// The service daemon whose history file already holds `entries`, and
    /// the owner's endpoint to it. History needs no browser, so it starts
    /// none.
    struct Running {
        runtime: tokio::runtime::Runtime,
        endpoint: Endpoint,
        _daemon: daemon::Daemon,
    }

    fn start(entries: &[serde_json::Value]) -> Running {
        let state = tempfile::tempdir().unwrap();
        let lines: String = entries.iter().map(|entry| format!("{entry}\n")).collect();
        std::fs::write(state.path().join("history.jsonl"), lines).unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (daemon, endpoint) = runtime.block_on(daemon::start_in(daemon::build_daemon(), state));
        Running {
            runtime,
            endpoint,
            _daemon: daemon,
        }
    }

    /// The window's connection to the service, as far as History uses it.
    struct Connection {
        endpoint: Endpoint,
        runtime: tokio::runtime::Handle,
        commands: mpsc::Receiver<Command>,
        updates: mpsc::Sender<Update>,
    }

    impl Connection {
        /// Answers each History command the window sent as its connection
        /// does, into the window's own update channel, until none is left.
        /// On this thread: the test scheduler takes no wake from another.
        fn answer(&mut self, cx: &mut TestAppContext) {
            loop {
                cx.run_until_parked();
                let Ok(command) = self.commands.try_recv() else {
                    return;
                };
                if let Command::History {
                    change,
                    text,
                    reply,
                } = command
                {
                    let answered = answer(&self.endpoint, change, text, reply, &self.updates);
                    assert!(self.runtime.block_on(answered), "the window is open");
                }
            }
        }

        /// Answers the window, then checks the addresses it shows.
        fn shows(
            &mut self,
            cx: &mut TestAppContext,
            window: WindowHandle<Shell>,
            expected: &[&str],
            label: &str,
        ) {
            self.answer(cx);
            assert_eq!(shown(cx, window).unwrap(), expected, "{label}");
        }
    }

    impl Running {
        fn connect(
            &self,
            commands: mpsc::Receiver<Command>,
            updates: mpsc::Sender<Update>,
        ) -> Connection {
            Connection {
                endpoint: self.endpoint.clone(),
                runtime: self.runtime.handle().clone(),
                commands,
                updates,
            }
        }

        /// The addresses the service keeps, newest first.
        fn kept(&self) -> Vec<String> {
            let entries = self
                .runtime
                .block_on(history::change(&self.endpoint, Change::None, None))
                .unwrap();
            entries.into_iter().map(|entry| entry.url).collect()
        }
    }

    fn view(cx: &mut TestAppContext, window: WindowHandle<Shell>) -> Entity<HistoryView> {
        window
            .update(cx, |shell, _, _| {
                shell.history.as_ref().unwrap().view.clone()
            })
            .unwrap()
    }

    fn rows(cx: &mut TestAppContext, window: WindowHandle<Shell>) -> Option<Vec<Row>> {
        let view = view(cx, window);
        cx.read(|cx| view.read(cx).rows().map(<[Row]>::to_vec))
    }

    fn shown(cx: &mut TestAppContext, window: WindowHandle<Shell>) -> Option<Vec<String>> {
        rows(cx, window).map(|rows| rows.into_iter().map(|row| row.url).collect())
    }

    /// #140: History opened before the connection reads once it is ready,
    /// searches title and address through the service, deletes one entry,
    /// and each Clear range removes only the visits inside it, in the view
    /// and in the service.
    #[gpui::test]
    fn the_view_searches_deletes_and_clears_through_the_service(cx: &mut TestAppContext) {
        cx.update(gpui_component::init);
        let now = unix_ms();
        let visit = |id: &str, url: &str, title: &str, ago: u64, agent: Option<&str>| {
            serde_json::json!({
                "id": id, "url": url, "title": title, "at": now - ago, "agent": agent,
            })
        };
        // The file is oldest first; the service lists newest first.
        let service = start(&[
            visit("h6", "http://old.test/weeks", "Last month", 30 * DAY, None),
            visit("h5", "http://old.test/days", "This week", 3 * DAY, None),
            visit(
                "h4",
                "http://old.test/hours",
                "Today",
                2 * 60 * MINUTE,
                None,
            ),
            visit(
                "h3",
                "http://pages.test/three",
                "Page Gamma",
                3 * MINUTE,
                None,
            ),
            visit(
                "h2",
                "http://pages.test/two",
                "Page Beta",
                2 * MINUTE,
                Some("w1"),
            ),
            visit(
                "h1",
                "http://pages.test/one",
                "Page Alpha",
                MINUTE,
                Some("w1"),
            ),
        ]);
        let (one, two, three) = (
            "http://pages.test/one",
            "http://pages.test/two",
            "http://pages.test/three",
        );
        let (hours, days, weeks) = (
            "http://old.test/hours",
            "http://old.test/days",
            "http://old.test/weeks",
        );
        let (actions, commands) = mpsc::channel(64);
        let (updates, changes) = mpsc::channel(64);
        let window = cx.add_window(|window, cx| Shell::new(window, cx, actions, changes, None));
        let mut connection = service.connect(commands, updates);

        // Opened before the connection: nothing can be read yet.
        window
            .update(cx, |shell, window, cx| shell.toggle_history(window, cx))
            .unwrap();
        connection.answer(cx);
        assert_eq!(shown(cx, window), None);
        // The connection says it is ready, as it does once it hosts the
        // window's workspace.
        connection
            .updates
            .try_send(Update::Ready(Frame::default(), None, None, None))
            .unwrap();
        let all = [one, two, three, hours, days, weeks];
        connection.shows(cx, window, &all, "read once ready");
        let marks: Vec<_> = rows(cx, window)
            .unwrap()
            .into_iter()
            .map(|row| row.agent)
            .collect();
        let agent = Some("Agent w1".to_owned());
        assert_eq!(
            marks,
            [agent.clone(), agent, None, None, None, None],
            "an agent's visits carry its mark"
        );

        // Only the title says Beta, in other case.
        for (text, expected) in [
            ("BETA", &[two][..]),
            ("pages.test", &[one, two, three]),
            ("no-such-page", &[]),
            ("", &all),
        ] {
            let view = view(cx, window);
            window
                .update(cx, |_, window, cx| {
                    view.update(cx, |view, cx| {
                        view.search().update(cx, |state, cx| {
                            state.set_value(text.to_owned(), window, cx);
                        });
                        view.ask(Change::None, cx);
                    });
                })
                .unwrap();
            connection.shows(cx, window, expected, text);
        }

        let view = view(cx, window);
        view.update(cx, |view, cx| view.ask(Change::Delete("h2".into()), cx));
        let left = [one, three, hours, days, weeks];
        connection.shows(cx, window, &left, "deleted");
        assert_eq!(service.kept(), left);

        // Each range clears its own visits and keeps the older ones.
        for (range, kept) in [
            (Range::Hour, &[hours, days, weeks][..]),
            (Range::Day, &[days, weeks]),
            (Range::Week, &[weeks]),
            (Range::All, &[]),
        ] {
            view.update(cx, |view, cx| {
                view.ask(Change::Clear(range.since(unix_ms())), cx);
            });
            connection.shows(cx, window, kept, &format!("{range:?} in the view"));
            assert_eq!(service.kept(), kept, "{range:?} in the service");
        }
    }
}
