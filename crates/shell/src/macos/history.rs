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
use super::{Command, Shell, sidebar, theme};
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
        self.history_command(HistoryCommand::Clear(range.since(unix_ms())), cx);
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
            .h(px(sidebar::TOOLBAR_HEIGHT))
            .flex()
            .items_center()
            .gap(px(8.))
            .pl(px(10.
                + (sidebar::TRAFFIC_LIGHTS_END - self.sidebar_width())
                    .max(0.)))
            .pr(px(12.))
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
                .px(px(28.))
                .py(px(24.))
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
            .gap(px(10.))
            .px(px(20.))
            .py(px(6.))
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
                            .text_size(theme::TEXT_XS)
                            .text_color(theme::FG_3)
                            .child(row.url.clone()),
                    ),
            )
            .children(row.agent.clone().map(|agent| {
                div()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .px(px(6.))
                    .rounded(theme::RADIUS_XS)
                    .bg(theme::SURFACE_3)
                    .text_size(theme::TEXT_XS)
                    .text_color(theme::INFO)
                    .child(Icon::new(IconName::Bot).size(px(12.)))
                    .child(agent)
            }))
            .child(
                div()
                    .flex_shrink_0()
                    .text_size(theme::TEXT_XS)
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
