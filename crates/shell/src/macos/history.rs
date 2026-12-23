//! The History view: the person's browsing history in place of the page,
//! searchable by title and address, with Delete per entry and Clear for the
//! last hour, day, week or everything. Entries an agent made carry its mark.

use clast_browser_sdk::HistoryEntry;
use gpui::{AnyElement, Context, Entity, SharedString, Subscription, Window, div, prelude::*, px};
use gpui_component::{
    Disableable as _, Icon, Placement, Sizable as _,
    button::{Button, ButtonVariants as _},
    input::{Input, InputEvent, InputState},
};
use gpui_kit_assets::IconName;

use super::sessions::unix_ms;
use super::{Command, Shell, Update, sidebar, theme};
use crate::history::{self, Range, Row};

pub(super) enum HistoryCommand {
    /// Read the list again.
    List,
    Delete(String),
    /// Remove the visits at or after the time, or all of them.
    Clear(Option<u64>),
}

pub(super) enum HistoryReply {
    View,
    Suggestions(tokio::sync::oneshot::Sender<Vec<HistoryEntry>>),
}

/// Answers one History command on the connection to the service: runs
/// `op`, reads the history for `text` and hands it to `reply`. `false`
/// once the window is gone.
pub(super) async fn answer(
    endpoint: &clast_browser_sdk::Endpoint,
    op: HistoryCommand,
    text: Option<String>,
    reply: HistoryReply,
    updates: &tokio::sync::mpsc::Sender<Update>,
) -> bool {
    if matches!(&reply, HistoryReply::Suggestions(reply) if reply.is_closed()) {
        return true;
    }
    let entries = run(endpoint, op, text.as_deref()).await;
    match reply {
        HistoryReply::View => updates.send(Update::History(entries)).await.is_ok(),
        HistoryReply::Suggestions(reply) => {
            let _ = reply.send(entries.unwrap_or_default());
            true
        }
    }
}

/// Runs `op` with the owner token, then reads the history for `text`.
async fn run(
    endpoint: &clast_browser_sdk::Endpoint,
    op: HistoryCommand,
    text: Option<&str>,
) -> Result<Vec<HistoryEntry>, String> {
    let read = async {
        let mut owner = endpoint.journal().await?;
        match op {
            HistoryCommand::List => {}
            HistoryCommand::Delete(id) => owner.browser().history_delete(&[id]).await?,
            HistoryCommand::Clear(since) => owner.browser().history_clear(since).await?,
        }
        owner.browser().history(text, Some(history::LIMIT)).await
    };
    read.await.map_err(|error| error.to_string())
}

pub(super) struct HistoryUi {
    search: Entity<InputState>,
    /// The last list the service gave; `None` until one arrives.
    rows: Option<Vec<Row>>,
    /// The last change or read failed; the shell's error says why.
    failed: bool,
    _subscription: Subscription,
}

impl Shell {
    pub fn history_open(&self) -> bool {
        self.history.is_some()
    }

    /// The listed entries, as the view draws them.
    pub fn history_rows(&self) -> Option<Vec<Row>> {
        self.history.as_ref()?.rows.clone()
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
        self.settings = None;
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search history"));
        let subscription = cx.subscribe_in(&search, window, |shell, _, event, _, cx| {
            if matches!(event, InputEvent::Change) {
                shell.refresh_history(cx);
            }
        });
        self.history = Some(HistoryUi {
            search,
            rows: None,
            failed: false,
            _subscription: subscription,
        });
        self.refresh_history(cx);
        cx.notify();
    }

    /// Searches title and address for `text`.
    pub fn search_history(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ui) = &self.history else {
            return;
        };
        ui.search
            .update(cx, |state, cx| state.set_value(text.to_owned(), window, cx));
        self.refresh_history(cx);
    }

    pub fn delete_history_entry(&mut self, id: String, cx: &mut Context<Self>) {
        self.history_command(HistoryCommand::Delete(id), cx);
    }

    pub fn clear_history(&mut self, range: Range, cx: &mut Context<Self>) {
        let now = unix_ms();
        let since = range.since(now);
        if let Some(dir) = &self.preferences
            && let Err(error) = crate::search_engines::forget_found(dir, since, now)
        {
            self.error = Some(error);
        }
        self.history_command(HistoryCommand::Clear(since), cx);
    }

    /// Reads the list again for the current search; nothing while closed.
    pub(super) fn refresh_history(&mut self, cx: &mut Context<Self>) {
        self.history_command(HistoryCommand::List, cx);
    }

    fn history_command(&mut self, op: HistoryCommand, cx: &mut Context<Self>) {
        let Some(ui) = &self.history else {
            return;
        };
        let text = history::query(ui.search.read(cx).value().as_ref());
        self.send(
            Command::History {
                op,
                text,
                reply: HistoryReply::View,
            },
            cx,
        );
    }

    /// Shows the list, or on a failed change or read keeps the rows shown
    /// so the person can retry, and says what failed.
    pub(super) fn set_history(
        &mut self,
        entries: Result<Vec<HistoryEntry>, String>,
        cx: &mut Context<Self>,
    ) {
        let Some(ui) = &mut self.history else {
            return;
        };
        match entries {
            Ok(entries) => {
                ui.rows = Some(history::rows(&entries, unix_ms()));
                ui.failed = false;
            }
            Err(error) => {
                ui.failed = true;
                self.error = Some(format!("History: {error}"));
            }
        }
        cx.notify();
    }

    /// The header strip in place of the address bar: the search field and
    /// the Clear ranges.
    pub(super) fn history_header(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let Some(ui) = &self.history else {
            return div().into_any_element();
        };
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
            .child(div().text_color(theme::FG_3).child("History"))
            .child(
                div().flex_1().min_w_0().child(
                    Input::new(&ui.search)
                        .bg(theme::SURFACE)
                        .border_color(theme::LINE)
                        .rounded(theme::RADIUS_SM)
                        .prefix(Icon::new(IconName::Search).xsmall().text_color(theme::FG_3)),
                ),
            )
            .child(div().text_color(theme::FG_3).child("Clear"))
            .children(Range::ALL.map(|range| {
                Button::new(SharedString::from(format!("clear-{range:?}")))
                    .ghost()
                    .small()
                    .label(range.label())
                    .disabled(!self.can_act())
                    .on_click(cx.listener(move |shell, _, _, cx| shell.clear_history(range, cx)))
            }))
            .child(
                Button::new("close-history")
                    .ghost()
                    .small()
                    .icon(IconName::Close)
                    .tooltip("Back to tabs (⌘Y)")
                    .tooltip_placement(Placement::Bottom)
                    .accessibility_label("Back to tabs")
                    .on_click(cx.listener(|shell, _, window, cx| shell.toggle_history(window, cx))),
            )
            .into_any_element()
    }

    /// The entries, over the hidden page.
    pub(super) fn history_page(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(ui) = &self.history else {
            return div().into_any_element();
        };
        let note = |text: &str| {
            div()
                .px(theme::ui(28.))
                .py(theme::ui(24.))
                .text_color(theme::FG_2)
                .child(text.to_owned())
        };
        let body = match &ui.rows {
            None if ui.failed => note("Could not read history.").into_any_element(),
            None => note("Reading history…").into_any_element(),
            Some(rows) if rows.is_empty() => note("No history to show.").into_any_element(),
            Some(rows) => div()
                .flex()
                .flex_col()
                .children(rows.iter().map(|row| self.history_row(row, cx)))
                .into_any_element(),
        };
        div()
            .id("history-page")
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .rounded(theme::RADIUS_MD)
            .bg(theme::SURFACE)
            .overflow_y_scroll()
            .child(body)
            .into_any_element()
    }

    fn history_row(&self, row: &Row, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let id = row.id.clone();
        div()
            .flex()
            .items_center()
            .gap(theme::ui(10.))
            .px(theme::ui(20.))
            .py(theme::ui(6.))
            .border_b_1()
            .border_color(theme::LINE)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .truncate()
                            .text_color(theme::FG)
                            .child(row.title.clone()),
                    )
                    .child(
                        div()
                            .truncate()
                            .text_size(theme::ui(theme::TEXT_XS))
                            .text_color(theme::FG_3)
                            .child(row.url.clone()),
                    ),
            )
            .children(row.agent.clone().map(|agent| {
                div()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap(theme::ui(4.))
                    .px(theme::ui(6.))
                    .rounded(theme::RADIUS_XS)
                    .bg(theme::SURFACE_3)
                    .text_size(theme::ui(theme::TEXT_XS))
                    .text_color(theme::INFO)
                    .child(Icon::new(IconName::Bot).size(theme::ui(12.)))
                    .child(agent)
            }))
            .child(
                div()
                    .flex_shrink_0()
                    .text_size(theme::ui(theme::TEXT_XS))
                    .text_color(theme::FG_3)
                    .child(row.when.clone()),
            )
            .child(
                Button::new(SharedString::from(format!("delete-{}", row.id)))
                    .ghost()
                    .xsmall()
                    .icon(IconName::Close)
                    .tooltip("Delete from history")
                    .tooltip_placement(Placement::Left)
                    .accessibility_label(format!("Delete {}", row.title))
                    .disabled(!self.can_act())
                    .on_click(cx.listener(move |shell, _, _, cx| {
                        shell.delete_history_entry(id.clone(), cx);
                    })),
            )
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
                if let Command::History { op, text, reply } = command {
                    let answered = answer(&self.endpoint, op, text, reply, &self.updates);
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
                .block_on(run(&self.endpoint, HistoryCommand::List, None))
                .unwrap();
            entries.into_iter().map(|entry| entry.url).collect()
        }
    }

    fn rows(cx: &mut TestAppContext, window: WindowHandle<Shell>) -> Option<Vec<Row>> {
        window
            .update(cx, |shell, _, _| shell.history_rows())
            .unwrap()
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
            window
                .update(cx, |shell, window, cx| {
                    shell.search_history(text, window, cx)
                })
                .unwrap();
            connection.shows(cx, window, expected, text);
        }

        window
            .update(cx, |shell, _, cx| {
                shell.delete_history_entry("h2".into(), cx)
            })
            .unwrap();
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
            window
                .update(cx, |shell, _, cx| shell.clear_history(range, cx))
                .unwrap();
            connection.shows(cx, window, kept, &format!("{range:?} in the view"));
            assert_eq!(service.kept(), kept, "{range:?} in the service");
        }
    }
}
