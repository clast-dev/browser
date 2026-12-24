//! The window's History screen: the shared view, and its reads and changes on
//! a connection of its own.

use clast_browser_sdk::{Endpoint, Error, HistoryEntry};
use gpui::{
    App, Context, Entity, Focusable as _, KeyBinding, SharedString, Subscription, SvgRenderer,
    Task, Window, actions, div, prelude::*,
};
use tokio::sync::mpsc;

use super::home::{HomeWindow, failure};
use super::replace_view;
use crate::history::{Change, change};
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

/// Answers the view's asks one after the other, so the list last shown is
/// the one last asked for.
async fn answer(
    endpoint: Endpoint,
    mut asks: mpsc::UnboundedReceiver<Ask>,
    answers: mpsc::UnboundedSender<Result<Vec<HistoryEntry>, Error>>,
) {
    while let Some((op, text)) = asks.recv().await {
        let entries = change(&endpoint, op, text.as_deref()).await;
        if answers.send(entries).is_err() {
            return;
        }
    }
}

pub(super) struct HistoryWindow {
    view: Entity<HistoryView>,
    endpoint: Endpoint,
    tasks: tokio::runtime::Handle,
    svg: SvgRenderer,
    /// The session marked in the list the person came from.
    selected: Option<String>,
    asks: mpsc::UnboundedSender<Ask>,
    /// Why the last change or read failed.
    error: Option<SharedString>,
    _events: Subscription,
    _listener: Task<()>,
}

impl HistoryWindow {
    pub fn new(
        endpoint: Endpoint,
        tasks: tokio::runtime::Handle,
        svg: SvgRenderer,
        selected: Option<String>,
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
            asks,
            error: None,
            _events: events,
            _listener: listener,
        }
    }

    fn show(&mut self, entries: Result<Vec<HistoryEntry>, Error>, cx: &mut Context<Self>) {
        self.error = entries
            .as_ref()
            .err()
            .map(|error| failure(error, self.endpoint.state_dir.as_deref()).into());
        self.view
            .update(cx, |view, cx| view.show(entries.as_deref().ok(), cx));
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
            .update(cx, |view, cx| view.toolbar(cx).into_any_element());
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(theme::BG)
            .text_color(theme::FG)
            .text_size(theme::ui(theme::TEXT_SM))
            .key_context(CONTEXT)
            .on_action(cx.listener(|host, _: &CloseHistory, window, cx| host.close(window, cx)))
            .child(
                div()
                    .flex_none()
                    .h(theme::ui(44.))
                    .px(theme::ui(12.))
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
