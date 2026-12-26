//! What Clast costs the machine: a gauge for the window's top strip, and the
//! details it opens, with the app, the service and the engines.

use std::rc::Rc;
use std::time::Instant;

use clast_browser_sdk::Stats;
use gpui::{
    AnyView, App, Context, EventEmitter, FocusHandle, Focusable, KeyDownEvent, Window, div,
    prelude::*, relative,
};
use gpui_component::{
    Selectable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
};

use super::theme;
use crate::sessions::size;
use crate::usage::{self, Mode, Options, RAM, Reading, Usage};

/// What the person asked the view's window for.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum UsageEvent {
    /// Open the details, or close them.
    Toggle,
    /// Keep how the person wants the gauge.
    Save(Options),
}

/// How the window shows the gauge's tooltip, and the keys that open the
/// details.
pub(crate) struct Hint {
    pub shortcut: &'static str,
    pub build: fn(&str, &mut Window, &mut App) -> AnyView,
}

/// The gauge ([`Self::gauge`]) and its details, which are what the view
/// renders as. The window places the two.
pub(crate) struct UsageView {
    focus: FocusHandle,
    usage: Usage,
    /// An agent uses Firefox, whose figures may be missing.
    pub hosted_firefox: bool,
    /// The details have a button that closes them.
    pub closes: bool,
}

impl EventEmitter<UsageEvent> for UsageView {}

impl Focusable for UsageView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl UsageView {
    pub fn new(options: Options, cx: &mut Context<Self>) -> Self {
        Self {
            focus: cx.focus_handle(),
            usage: Usage {
                options,
                ..Usage::default()
            },
            hosted_firefox: false,
            closes: false,
        }
    }

    /// Takes a measurement of the app and the service.
    pub fn record(&mut self, reading: Reading, cx: &mut Context<Self>) {
        self.usage.record(reading);
        cx.notify();
    }

    /// Takes the service's stats, or that it gave none.
    pub fn show(&mut self, stats: Option<(Rc<Stats>, Reading)>, cx: &mut Context<Self>) {
        (self.usage.stats, self.usage.detail) = stats.unzip();
        cx.notify();
    }

    /// Forgets the figures, which belong to the connection that ended.
    pub fn disconnect(&mut self, cx: &mut Context<Self>) {
        self.usage.disconnect();
        cx.notify();
    }

    /// Draws again, so figures age when no new ones come.
    pub fn age(&self, cx: &mut Context<Self>) {
        if self.usage.reading.is_some() || self.usage.detail.is_some() {
            cx.notify();
        }
    }

    fn choose(&mut self, key: &str, cx: &mut Context<Self>) {
        if self.usage.choose(key) {
            cx.emit(UsageEvent::Save(self.usage.options));
            cx.notify();
        }
    }

    /// The gauge for the window's top strip. It has a `hint` while the
    /// details are closed.
    pub fn gauge(&self, hint: Option<Hint>, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let open = hint.is_none();
        let reading = self.usage.reading();
        let mode = self.usage.options.mode;
        let cpu = reading.and_then(Reading::capacity);
        let ram = reading.and_then(|r| r.memory_share(*RAM));
        let label = |share: Option<f64>| {
            share.map_or_else(
                || "—".into(),
                |v| {
                    if v > 0. && v < 1. {
                        "<1%".into()
                    } else {
                        format!("{v:.0}%")
                    }
                },
            )
        };
        let view = cx.weak_entity();
        let line = |name: &'static str, share: Option<f64>| {
            div()
                .w_full()
                .flex()
                .justify_between()
                .text_size(theme::ui(theme::TEXT_XS))
                .line_height(theme::ui(12.))
                .child(name)
                .child(label(share))
        };
        let track = |name: &'static str, share: Option<f64>| {
            div()
                .w(theme::ui(62.))
                .flex()
                .flex_col()
                .gap(theme::ui(3.))
                .child(line(name, share))
                .child(
                    div()
                        .w_full()
                        .h(theme::ui(3.))
                        .rounded(theme::RADIUS_XS)
                        .bg(theme::SURFACE_3)
                        .when_some(share, |bar, value| {
                            bar.child(
                                div()
                                    .h_full()
                                    .w(relative((value / 100.).min(1.) as f32))
                                    .bg(theme::INFO),
                            )
                        }),
                )
        };
        let description = match mode {
            Mode::Cpu => format!("CPU {} of capacity", label(cpu)),
            Mode::Memory => format!("RAM {} of physical memory", label(ram)),
            Mode::Both => format!(
                "CPU {} of capacity, RAM {} of physical memory",
                label(cpu),
                label(ram)
            ),
        };
        div()
            .id("usage-gauge")
            .debug_selector(|| "usage-gauge".to_owned())
            .flex_shrink_0()
            .when_some(hint, |gauge, hint| {
                gauge.tooltip(move |window, cx| {
                    let summary = view
                        .upgrade()
                        .and_then(|view| view.read(cx).usage.reading().map(Reading::summary))
                        .unwrap_or_else(|| "Clast CPU and RAM unavailable".into());
                    let text = format!("{summary}\nClick or press {} for details", hint.shortcut);
                    (hint.build)(&text, window, cx)
                })
            })
            .child(
                Button::new("toggle-usage")
                    .ghost()
                    .selected(open)
                    .w(theme::ui(76.))
                    .h(theme::ui(28.))
                    .px_1()
                    .tab_stop(true)
                    .accessibility_label(format!(
                        "Clast {description}, partial. Toggle resource details"
                    ))
                    .child(match mode {
                        Mode::Cpu => track("CPU", cpu),
                        Mode::Memory => track("RAM", ram),
                        Mode::Both => div()
                            .w(theme::ui(62.))
                            .flex()
                            .flex_col()
                            .child(line("CPU", cpu))
                            .child(line("RAM", ram)),
                    })
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(UsageEvent::Toggle))),
            )
    }

    fn controls(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let options = self.usage.options;
        let control = |key: &'static str, title: &'static str, selected: bool| {
            Button::new(format!("usage-option-{key}"))
                .small()
                .ghost()
                .tab_stop(true)
                .selected(selected)
                .label(format!("{title}  {}", key.to_ascii_uppercase()))
                .on_click(cx.listener(move |view, _, _, cx| view.choose(key, cx)))
        };
        div()
            .debug_selector(move || format!("usage-{}", options.mode.name()))
            .flex()
            .flex_wrap()
            .gap_1()
            .child(control("1", "CPU", options.mode == Mode::Cpu))
            .child(control("2", "Memory", options.mode == Mode::Memory))
            .child(control("3", "Both", options.mode == Mode::Both))
            .child(control(
                "h",
                if options.history {
                    "History on"
                } else {
                    "History off"
                },
                options.history,
            ))
            .child(control("r", "Reset", false))
    }

    fn history(&self) -> impl IntoElement + use<> {
        let slots = self.usage.trend.slots(Instant::now());
        let row = |index: usize, title: &'static str| {
            div()
                .flex()
                .items_end()
                .gap_1()
                .child(div().w(theme::ui(38.)).child(title))
                .children(slots.iter().map(|slot| {
                    let mut cell = div()
                        .w(theme::ui(26.))
                        .h(theme::ui(20.))
                        .flex()
                        .items_end()
                        .justify_center();
                    if let Some(value) = slot[index] {
                        cell = cell.child(
                            div()
                                .w_full()
                                .h(theme::ui((value as f32 * 0.2).clamp(1., 20.)))
                                .bg(theme::INFO),
                        );
                    } else {
                        cell = cell.child("—");
                    }
                    cell
                }))
        };
        div()
            .debug_selector(|| "usage-history".to_owned())
            .flex()
            .flex_col()
            .gap_1()
            .text_size(theme::ui(theme::TEXT_XS))
            .child("App and service · Last minute · 5s intervals · 0–100% · — unavailable")
            .when(self.usage.options.mode != Mode::Memory, |chart| {
                chart.child(row(0, "CPU"))
            })
            .when(self.usage.options.mode != Mode::Cpu, |chart| {
                chart.child(row(1, "RAM"))
            })
    }
}

impl Render for UsageView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let reading = self.usage.reading();
        let age_text = reading.map_or_else(|| "Waiting for a sample".into(), |r| usage::age(r.at));
        let cores = reading.and_then(|r| r.cores).map_or_else(
            || "Capacity unavailable".into(),
            |n| format!("Capacity of {n} logical cores"),
        );
        let current = reading.filter(|r| usage::fresh(r.at));
        let app = current.map(|r| r.app).unwrap_or_default();
        let service = current.map(|r| r.service).unwrap_or_default();
        let total = current.map(Reading::total).unwrap_or_default();
        let scope = reading.map_or("Measured usage", Reading::scope);
        let stats = self.usage.stats();
        let engine = usage::engine_summary(stats, self.hosted_firefox);
        let legacy = stats.is_some_and(|(stats, _)| !usage::coordinated(stats));
        let coverage = stats
            .filter(|(stats, _)| !stats.coverage_notes.is_empty())
            .map_or_else(
                || usage::COVERAGE.into(),
                |(stats, _)| stats.coverage_notes.join("\n"),
            );
        div()
            .id("usage-details")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|view, event: &KeyDownEvent, _, cx| {
                let key = event.keystroke.key.as_str();
                if !event.keystroke.modifiers.modified()
                    && matches!(key, "1" | "2" | "3" | "h" | "r")
                {
                    if !event.is_held {
                        view.choose(key, cx);
                    }
                    cx.stop_propagation();
                }
            }))
            .debug_selector(|| "usage-details".to_owned())
            .flex()
            .flex_col()
            .overflow_y_scroll()
            .gap_1()
            .px_4()
            .py_3()
            .bg(theme::SURFACE)
            .border_b_1()
            .border_color(theme::LINE)
            .text_size(theme::ui(theme::TEXT_SM))
            .text_color(theme::FG)
            .when(self.closes, |panel| {
                panel.child(
                    div().flex().justify_end().child(
                        div().debug_selector(|| "close-usage".to_owned()).child(
                            Button::new("close-usage")
                                .small()
                                .label("Close")
                                .accessibility_label("Close resource usage")
                                .on_click(cx.listener(|_, _, _, cx| cx.emit(UsageEvent::Toggle))),
                        ),
                    ),
                )
            })
            .child(
                div()
                    .flex()
                    .justify_between()
                    .child("Clast resource usage")
                    .child(div().text_color(theme::FG_2).child(age_text)),
            )
            .child(self.controls(cx))
            .when(self.usage.options.history, |panel| {
                panel.child(self.history())
            })
            .child(format!("{scope}   ·   {}", total.summary()))
            .child(div().text_color(theme::FG_2).child(match *RAM {
                Some(bytes) => {
                    format!("RAM share uses {} of physical memory as 100%.", size(bytes))
                }
                None => "Physical memory capacity unavailable.".into(),
            }))
            .child(format!("App   ·   {}", app.summary()))
            .child(format!("Service   ·   {}", service.summary()))
            .child(div().mt_1().child(engine))
            .child(div().text_color(theme::FG_2).child(format!(
                "{cores}. CPU estimates use overlapping samples. 100% means one full core."
            )))
            .when(legacy, |details| {
                details.child(
                    div().text_color(theme::FG_2).child(
                        "Engine figures come from a separate sample on this service version.",
                    ),
                )
            })
            .children(usage::APP_SCOPE.map(|scope| div().text_color(theme::FG_2).child(scope)))
            .child(div().text_color(theme::FG_2).child(coverage))
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, rc::Rc};

    use gpui::{Entity, Modifiers, TestAppContext, VisualTestContext};
    use gpui_component::Root;

    use super::*;

    /// A window that only places the view, as each system's window does.
    struct Host(Entity<UsageView>);

    impl Render for Host {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let gauge = self
                .0
                .update(cx, |view, cx| view.gauge(None, cx).into_any_element());
            div()
                .size_full()
                .flex()
                .flex_col()
                .child(div().flex().child(gauge))
                .child(self.0.clone())
        }
    }

    type Events = Rc<RefCell<Vec<UsageEvent>>>;

    fn open(cx: &mut TestAppContext) -> (Entity<UsageView>, Events, &mut VisualTestContext) {
        cx.update(crate::ui::init);
        let events = Events::default();
        let heard = events.clone();
        let mut opened = None;
        let (_, window) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| {
                let mut view = UsageView::new(Options::default(), cx);
                view.closes = true;
                view
            });
            cx.subscribe(&view, move |_, _, event: &UsageEvent, _| {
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

    #[gpui::test]
    fn the_keys_change_the_gauge_and_ask_the_window_to_keep_it(cx: &mut TestAppContext) {
        let (_, events, window) = open(cx);
        for (key, selector, mode, history) in [
            ("2", "usage-Memory", Mode::Memory, false),
            ("3", "usage-Both", Mode::Both, false),
            ("h", "usage-history", Mode::Both, true),
            ("r", "usage-CPU", Mode::Cpu, false),
        ] {
            window.simulate_keystrokes(key);
            window.run_until_parked();
            assert!(window.debug_bounds(selector).is_some(), "{selector}");
            assert_eq!(
                events.borrow_mut().pop(),
                Some(UsageEvent::Save(Options { mode, history }))
            );
        }
        assert!(window.debug_bounds("usage-history").is_none());
        window.simulate_keystrokes("x ctrl-h");
        assert_eq!(*events.borrow(), []);
    }

    #[gpui::test]
    fn the_gauge_and_the_close_button_ask_to_close(cx: &mut TestAppContext) {
        let (_, events, window) = open(cx);
        for selector in ["usage-gauge", "close-usage"] {
            let button = window.debug_bounds(selector).expect(selector);
            window.simulate_click(button.center(), Modifiers::none());
            assert_eq!(events.borrow_mut().pop(), Some(UsageEvent::Toggle));
        }
    }

    #[gpui::test]
    fn small_windows_scroll_the_details(cx: &mut TestAppContext) {
        let (_, _, window) = open(cx);
        window.simulate_resize(gpui::size(gpui::px(420.), gpui::px(200.)));
        window.run_until_parked();
        let details = window.debug_bounds("usage-details").unwrap();
        assert!(details.bottom() <= gpui::px(200.), "{details:?}");
        assert!(details.right() <= gpui::px(420.), "{details:?}");
    }

    #[gpui::test]
    fn figures_of_the_app_stay_when_the_service_gives_none(cx: &mut TestAppContext) {
        let (view, _, window) = open(cx);
        let stats: Stats = serde_json::from_value(serde_json::json!({
            "service": {"pid": 2, "kind": "service"}, "sessions": [],
        }))
        .unwrap();
        view.update(window, |view, cx| {
            view.record(usage::sample(None), cx);
            view.show(Some((Rc::new(stats), usage::sample(None))), cx);
            assert!(view.usage.stats().is_some());
            view.show(None, cx);
            assert!(view.usage.stats().is_none() && view.usage.reading().is_some());
        });
        window.run_until_parked();
    }
}
