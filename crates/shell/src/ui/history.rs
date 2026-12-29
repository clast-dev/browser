//! The person's browsing history, searchable by title and address, with
//! Delete per entry and Clear for the last hour, day, week or everything.
//! Entries an agent made carry its mark.

use clast_browser_sdk::HistoryEntry;
use gpui::{
    AnyElement, App, Context, Entity, EventEmitter, FocusHandle, Focusable, SharedString,
    Subscription, Window, div, prelude::*,
};
use gpui_component::{
    Disableable as _, Icon, Placement, Sizable as _,
    button::{Button, ButtonVariants as _},
    input::{Input, InputEvent, InputState},
};
use gpui_kit_assets::IconName;

use super::theme;
use crate::history::{self, Change, Range, Row};
use crate::sessions::unix_ms;

/// What the person asked the view's window for.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum HistoryEvent {
    /// Make the change, read the history for the search text, and hand the
    /// answer to [`HistoryView::show`].
    Ask(Change, Option<String>),
    Close,
}

/// How the window's own words name closing the view.
pub(crate) struct Back {
    pub label: &'static str,
    pub shortcut: &'static str,
}

/// The view's controls ([`Self::toolbar`]) and its list, which is what it
/// renders as. The window places the two.
pub(crate) struct HistoryView {
    search: Entity<InputState>,
    back: Back,
    /// The last list the service gave; `None` until one arrives.
    rows: Option<Vec<Row>>,
    /// The last change or read failed; the window says why.
    failed: bool,
    /// The window can reach the service.
    pub ready: bool,
    _subscription: Subscription,
}

impl EventEmitter<HistoryEvent> for HistoryView {}

impl Focusable for HistoryView {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.search.focus_handle(cx)
    }
}

impl HistoryView {
    pub fn new(back: Back, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search history"));
        let subscription = cx.subscribe(&search, |view: &mut Self, _, event, cx| {
            if matches!(event, InputEvent::Change) {
                view.ask(Change::None, cx);
            }
        });
        Self {
            search,
            back,
            rows: None,
            failed: false,
            ready: true,
            _subscription: subscription,
        }
    }

    /// Asks for `change`, then for the list for the current search.
    pub fn ask(&self, change: Change, cx: &mut Context<Self>) {
        let text = history::query(self.search.read(cx).value().as_ref());
        cx.emit(HistoryEvent::Ask(change, text));
    }

    /// Shows the list. After a failed change or read the rows stay, so the
    /// person can try again.
    pub fn show(&mut self, entries: Option<&[HistoryEntry]>, cx: &mut Context<Self>) {
        self.failed = entries.is_none();
        if let Some(entries) = entries {
            self.rows = Some(history::rows(entries, unix_ms()));
        }
        cx.notify();
    }

    /// The search field, the Clear ranges and Close, for the window's top
    /// strip. `wraps` lets a strip that can grow keep the search field usable
    /// in a narrow window. Close stays at the end of the first row.
    pub fn toolbar(&self, wraps: bool, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let controls = div()
            .flex_1()
            .min_w_0()
            .flex()
            .when(wraps, |bar| bar.flex_wrap())
            .items_center()
            .gap(theme::ui(8.))
            .child(div().text_color(theme::FG_3).child("History"))
            .child(
                div()
                    .debug_selector(|| "history-search".to_owned())
                    .flex_1()
                    .min_w(theme::ui(if wraps { 180. } else { 0. }))
                    .child(
                        Input::new(&self.search)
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
                    .disabled(!self.ready)
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.ask(Change::Clear(range.since(unix_ms())), cx);
                    }))
            }));
        let close = Button::new("close-history")
            .ghost()
            .small()
            .icon(IconName::Close)
            .tooltip(format!("{} ({})", self.back.label, self.back.shortcut))
            .tooltip_placement(Placement::Bottom)
            .accessibility_label(self.back.label)
            .on_click(cx.listener(|_, _, _, cx| cx.emit(HistoryEvent::Close)));
        div()
            .flex_1()
            .min_w_0()
            .flex()
            .items_start()
            .gap(theme::ui(8.))
            .child(controls)
            .child(
                div()
                    .debug_selector(|| "close-history".to_owned())
                    .flex_none()
                    // As high as the search field, beside which it is.
                    .h_8()
                    .flex()
                    .items_center()
                    .child(close),
            )
    }

    fn row(&self, row: &Row, cx: &mut Context<Self>) -> impl IntoElement + use<> {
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
                    .disabled(!self.ready)
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.ask(Change::Delete(id.clone()), cx);
                    })),
            )
    }

    fn list(&self, cx: &mut Context<Self>) -> AnyElement {
        let note = |text: &'static str| {
            div()
                .px(theme::ui(28.))
                .py(theme::ui(24.))
                .text_color(theme::FG_2)
                .child(text)
                .into_any_element()
        };
        match &self.rows {
            None if self.failed => note("Could not read history."),
            None => note("Reading history…"),
            Some(rows) if rows.is_empty() => note("No history to show."),
            Some(rows) => div()
                .flex()
                .flex_col()
                .children(rows.iter().map(|row| self.row(row, cx)))
                .into_any_element(),
        }
    }
}

impl Render for HistoryView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("history-page")
            .size_full()
            .rounded(theme::RADIUS_MD)
            .bg(theme::SURFACE)
            .overflow_y_scroll()
            .child(self.list(cx))
    }
}

#[cfg(test)]
impl HistoryView {
    pub fn rows(&self) -> Option<&[Row]> {
        self.rows.as_deref()
    }

    pub fn search(&self) -> &Entity<InputState> {
        &self.search
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, rc::Rc};

    use gpui::{KeyDownEvent, KeyUpEvent, Keystroke, TestAppContext, VisualTestContext};
    use gpui_component::Root;

    use super::*;

    /// A window that only places the view, as each system's window does.
    struct Host(Entity<HistoryView>);

    impl Render for Host {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let toolbar = self
                .0
                .update(cx, |view, cx| view.toolbar(true, cx).into_any_element());
            div()
                .size_full()
                .flex()
                .flex_col()
                .child(toolbar)
                .child(div().flex_1().min_h_0().child(self.0.clone()))
        }
    }

    type Events = Rc<RefCell<Vec<HistoryEvent>>>;

    fn open(cx: &mut TestAppContext) -> (Entity<HistoryView>, Events, &mut VisualTestContext) {
        cx.update(crate::ui::init);
        let events = Events::default();
        let heard = events.clone();
        let mut opened = None;
        let (_, window) = cx.add_window_view(|window, cx| {
            let back = Back {
                label: "Back to tabs",
                shortcut: "Ctrl+H",
            };
            let view = cx.new(|cx| HistoryView::new(back, window, cx));
            cx.subscribe(&view, move |_, _, event: &HistoryEvent, _| {
                heard.borrow_mut().push(event.clone());
            })
            .detach();
            view.focus_handle(cx).focus(window, cx);
            opened = Some(view.clone());
            let host = cx.new(|_| Host(view));
            Root::new(host, window, cx)
        });
        (opened.unwrap(), events, window)
    }

    fn entry(id: &str, title: &str) -> HistoryEntry {
        serde_json::from_value(serde_json::json!({
            "id": id, "url": format!("http://{id}.test/"), "title": title,
            "at": unix_ms(), "agent": null,
        }))
        .unwrap()
    }

    #[gpui::test]
    fn typed_text_asks_the_window_for_that_search(cx: &mut TestAppContext) {
        let (_, events, window) = open(cx);
        window.simulate_input("docs");
        assert_eq!(
            events.borrow().last(),
            Some(&HistoryEvent::Ask(Change::None, Some("docs".into())))
        );
    }

    #[gpui::test]
    fn the_keys_reach_clear_while_the_service_answers(cx: &mut TestAppContext) {
        let (view, events, window) = open(cx);
        // A button acts on the release.
        let enter = |window: &mut VisualTestContext| {
            let keystroke = Keystroke::parse("enter").unwrap();
            window.simulate_event(KeyDownEvent {
                keystroke: keystroke.clone(),
                is_held: false,
                prefer_character_input: false,
            });
            window.simulate_event(KeyUpEvent { keystroke });
        };
        window.simulate_keystrokes("tab");
        enter(window);
        assert!(matches!(
            events.borrow_mut().pop(),
            Some(HistoryEvent::Ask(Change::Clear(Some(_)), None))
        ));
        view.update(window, |view, cx| {
            view.ready = false;
            cx.notify();
        });
        window.run_until_parked();
        enter(window);
        assert_eq!(*events.borrow(), []);
    }

    #[gpui::test]
    fn a_narrow_strip_keeps_the_search_field_usable(cx: &mut TestAppContext) {
        let (_, _, window) = open(cx);
        for width in [354., 420., 960.] {
            window.simulate_resize(gpui::size(gpui::px(width), gpui::px(260.)));
            window.run_until_parked();
            let field = window.debug_bounds("history-search").unwrap();
            assert!(field.size.width >= gpui::px(180.), "{width}: {field:?}");
            assert!(field.right() <= gpui::px(width), "{width}: {field:?}");
            // Not among the ranges that clear, which wrap.
            let close = window.debug_bounds("close-history").unwrap();
            assert_eq!(close.right(), gpui::px(width), "{width}");
            assert_eq!(close.center().y, field.center().y, "{width}");
        }
    }

    #[gpui::test]
    fn a_failed_change_keeps_the_rows_to_try_again(cx: &mut TestAppContext) {
        let (view, _, window) = open(cx);
        let titles = |window: &VisualTestContext| {
            window.read(|cx| {
                let rows = view.read(cx).rows()?;
                Some(rows.iter().map(|row| row.title.clone()).collect::<Vec<_>>())
            })
        };
        assert_eq!(titles(window), None);
        view.update(window, |view, cx| {
            view.show(Some(&[entry("a", "First"), entry("b", "Second")]), cx);
        });
        window.run_until_parked();
        assert_eq!(titles(window).unwrap(), ["First", "Second"]);
        view.update(window, |view, cx| view.show(None, cx));
        window.run_until_parked();
        assert_eq!(titles(window).unwrap(), ["First", "Second"]);
        assert!(window.read(|cx| view.read(cx).failed));
    }
}
