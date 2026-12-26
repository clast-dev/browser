//! The window's History screen: the shared view, and its reads and changes on
//! a connection of its own.

use std::time::Duration;

use clast_browser_sdk::{Endpoint, HistoryEntry};
use gpui::{
    App, Context, Entity, Focusable as _, KeyBinding, SharedString, Subscription, SvgRenderer,
    Task, Window, actions, div, prelude::*,
};
use tokio::sync::mpsc;
use tokio::time::timeout;

use super::home::{HomeWindow, NO_ANSWER, failure};
use super::replace_view;
use crate::history::{Change, change};
use crate::sessions::SessionKey;
use crate::ui::history::{Back, HistoryEvent, HistoryView};
use crate::ui::theme;

actions!(history_window, [CloseHistory]);

const CONTEXT: &str = "HistoryWindow";

pub(super) fn bind_keys(cx: &mut App) {
    // The search field has a Ctrl+H of its own, which this one outranks as
    // the later binding.
    cx.bind_keys(
        ["HistoryWindow", "HistoryWindow > Input"]
            .map(|context| KeyBinding::new("ctrl-h", CloseHistory, Some(context))),
    );
}

type Ask = (Change, Option<String>);

/// The list, or for the person why there is none.
type Answer = Result<Vec<HistoryEntry>, String>;

/// How long the service may take for one ask.
const ANSWER_WITHIN: Duration = Duration::from_secs(5);

/// Answers the view's asks one after the other, so the list last shown is
/// the one last asked for. Once the screen is gone no more lists are read,
/// but a change the person made still reaches the service.
async fn answer(
    endpoint: Endpoint,
    mut asks: mpsc::UnboundedReceiver<Ask>,
    answers: mpsc::UnboundedSender<Answer>,
) {
    while let Some((op, text)) = asks.recv().await {
        let only_reads = op == Change::None;
        let entries = tokio::select! {
            biased;
            () = answers.closed(), if only_reads => continue,
            entries = timeout(ANSWER_WITHIN, change(&endpoint, op, text.as_deref())) => entries,
        };
        let entries = match entries {
            Ok(entries) => entries.map_err(|error| failure(&error, endpoint.state_dir.as_deref())),
            Err(_) => Err(NO_ANSWER.into()),
        };
        answers.send(entries).ok();
    }
}

pub(super) struct HistoryWindow {
    view: Entity<HistoryView>,
    endpoint: Endpoint,
    tasks: tokio::runtime::Handle,
    svg: SvgRenderer,
    /// The session marked in the list the person came from.
    selected: Option<SessionKey>,
    /// The keys that opened the screen are still down, and their repeats do
    /// not close it.
    held: bool,
    asks: mpsc::UnboundedSender<Ask>,
    /// Why the last change or read failed.
    error: Option<SharedString>,
    _events: Subscription,
    _listener: Task<()>,
}

impl HistoryWindow {
    /// `held` says that keys opened it, not the pointer.
    pub fn new(
        endpoint: Endpoint,
        tasks: tokio::runtime::Handle,
        svg: SvgRenderer,
        selected: Option<SessionKey>,
        held: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        window.set_window_title("Clast Browser — History");
        let (asks, asked) = mpsc::unbounded_channel();
        let (answers, mut answered) = mpsc::unbounded_channel();
        tasks.spawn(answer(endpoint.clone(), asked, answers));
        let back = Back {
            label: "Back to sessions",
            shortcut: "Ctrl+H",
        };
        let view = cx.new(|cx| HistoryView::new(back, window, cx));
        let events = cx.subscribe_in(&view, window, |host, _, event, window, cx| match event {
            HistoryEvent::Ask(change, text) => {
                host.asks.send((change.clone(), text.clone())).ok();
            }
            HistoryEvent::Close => host.close(window, cx),
        });
        let listener = cx.spawn(async move |this, cx| {
            while let Some(entries) = answered.recv().await {
                let shown = this.update(cx, |host, cx| host.show(entries, cx));
                if shown.is_err() {
                    break;
                }
            }
        });
        view.focus_handle(cx).focus(window, cx);
        asks.send((Change::None, None)).ok();
        Self {
            view,
            endpoint,
            tasks,
            svg,
            selected,
            held,
            asks,
            error: None,
            _events: events,
            _listener: listener,
        }
    }

    fn show(&mut self, entries: Answer, cx: &mut Context<Self>) {
        self.view
            .update(cx, |view, cx| view.show(entries.as_deref().ok(), cx));
        self.error = entries.err().map(Into::into);
        cx.notify();
    }

    fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (endpoint, tasks) = (self.endpoint.clone(), self.tasks.clone());
        let (svg, selected) = (self.svg.clone(), self.selected.clone());
        replace_view(window, cx, |window, cx| {
            HomeWindow::new(endpoint, tasks, svg, selected, window, cx)
        });
    }
}

impl Render for HistoryWindow {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let toolbar = self
            .view
            .update(cx, |view, cx| view.toolbar(true, cx).into_any_element());
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(theme::BG)
            .text_color(theme::FG)
            .text_size(theme::ui(theme::TEXT_SM))
            .key_context(CONTEXT)
            .on_action(cx.listener(|host, _: &CloseHistory, window, cx| {
                if !host.held {
                    host.close(window, cx);
                }
            }))
            .on_key_up(cx.listener(|host, _, _, _| host.held = false))
            .child(
                div()
                    .flex_none()
                    .min_h(theme::ui(44.))
                    .px(theme::ui(12.))
                    .py(theme::ui(6.))
                    .flex()
                    .items_center()
                    .border_b_1()
                    .border_color(theme::LINE)
                    .child(toolbar),
            )
            .children(self.error.clone().map(|error| {
                div()
                    .flex_none()
                    .px(theme::ui(12.))
                    .py(theme::ui(8.))
                    .text_color(theme::NEGATIVE)
                    .child(error)
            }))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .p(theme::ui(8.))
                    .child(self.view.clone()),
            )
    }
}
