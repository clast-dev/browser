//! Usage in the Mac window: the shared gauge in the toolbar, its details over
//! the page, and what both need from the connection to the service.

use std::rc::Rc;
use std::time::Instant;

use clast_browser_sdk::Stats;
use gpui::{Context, Entity, Focusable as _, Subscription, Window, div, prelude::*, relative};

use super::{Shell, sessions::SessionCommand, sidebar_hint, theme};
use crate::ui::usage::{Hint, UsageEvent, UsageView};
use crate::usage::{Options, Reading};

pub(super) struct UsageUi {
    pub(super) open: bool,
    /// When the service's stats that the window holds were read.
    pub(super) stats_at: Option<Instant>,
    pub(super) view: Entity<UsageView>,
    _subscriptions: [Subscription; 2],
}

impl UsageUi {
    pub(super) fn load(
        dir: Option<&std::path::Path>,
        window: &mut Window,
        cx: &mut Context<Shell>,
    ) -> Self {
        let options = dir.map(Options::load).unwrap_or_default();
        let view = cx.new(|cx| UsageView::new(options, cx));
        let events = cx.subscribe_in(&view, window, |shell, _, event, window, cx| match event {
            UsageEvent::Toggle => shell.toggle_usage(window, cx),
            UsageEvent::Save(options) => {
                if let Some(dir) = &shell.preferences
                    && let Err(error) = options.save(dir)
                {
                    shell.error = Some(format!("Could not save the usage indicator: {error}"));
                    cx.notify();
                }
            }
        });
        // The toolbar draws the gauge as a part of the shell.
        let redraw = cx.observe(&view, |_, _, cx| cx.notify());
        Self {
            open: false,
            stats_at: None,
            view,
            _subscriptions: [events, redraw],
        }
    }
}

impl Shell {
    pub(super) fn toggle_usage(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings_open() || self.history_open() {
            return;
        }
        self.usage.open = !self.usage.open;
        let focus = self.usage.view.focus_handle(cx);
        if self.usage.open {
            focus.focus(window, cx);
        } else if focus.contains_focused(window, cx) {
            self.focus.focus(window, cx);
        }
        if self.usage.open && self.connected {
            let _ = self.actions.try_send(SessionCommand::Stats.into());
        }
        cx.notify();
    }

    pub(super) fn record_usage(&mut self, reading: Reading, cx: &mut Context<Self>) {
        self.usage
            .view
            .update(cx, |view, cx| view.record(reading, cx));
    }

    pub(super) fn show_stats(&mut self, stats: Option<(Stats, Reading)>, cx: &mut Context<Self>) {
        let stats = stats.map(|(stats, reading)| (Rc::new(stats), reading));
        self.sessions.stats = stats.as_ref().map(|(stats, _)| stats.clone());
        self.usage.stats_at = stats.as_ref().map(|(_, reading)| reading.at);
        self.usage.view.update(cx, |view, cx| view.show(stats, cx));
    }

    /// Forgets the figures of the connection that ended.
    pub(super) fn disconnect_usage(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let view = self.usage.view.clone();
        if view.focus_handle(cx).contains_focused(window, cx) {
            self.focus.focus(window, cx);
        }
        self.usage.open = false;
        self.usage.stats_at = None;
        view.update(cx, |view, cx| view.disconnect(cx));
    }

    pub(super) fn usage_button(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let hint = (!self.usage.open).then_some(Hint {
            shortcut: "⌥⌘U",
            build: |text, window, cx| {
                sidebar_hint::build(text, None, sidebar_hint::Place::Toolbar, window, cx)
            },
        });
        self.usage
            .view
            .update(cx, |view, cx| view.gauge(hint, cx).into_any_element())
    }

    /// Whether the toolbar is at least this wide at an interface size of 100%.
    fn toolbar_spans(&self, points: f32) -> bool {
        self.viewport.is_none_or(|viewport| {
            f32::from(viewport.width) - self.sidebar_width() >= points * theme::scale()
        })
    }

    /// Whether the toolbar has room for more than the address and its buttons.
    pub(super) fn toolbar_has_room(&self) -> bool {
        self.toolbar_spans(480.)
    }

    /// Whether the toolbar also has room for a button with a text.
    pub(super) fn toolbar_fits_text(&self) -> bool {
        self.toolbar_spans(540.)
    }

    pub(super) fn usage_details(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let hosted_firefox = self
            .sessions
            .list
            .iter()
            .flatten()
            .any(|s| s.engine.as_deref() == Some("firefox"));
        let closes = !self.toolbar_has_room();
        self.usage.view.update(cx, |view, _| {
            view.hosted_firefox = hosted_firefox;
            view.closes = closes;
        });
        div()
            .flex()
            .flex_col()
            .min_h_0()
            .max_h(relative(0.65))
            .child(self.usage.view.clone())
    }
}

#[cfg(test)]
mod tests {
    use tokio::sync::mpsc;

    use super::*;

    #[gpui::test]
    fn the_window_says_when_it_cannot_keep_the_gauges_options(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let dir = tempfile::tempdir().unwrap();
        // A folder in the place of the file.
        std::fs::create_dir(dir.path().join("usage-indicator")).unwrap();
        let preferences = Some(dir.path().to_owned());
        let (shell, cx) = cx.add_window_view(|window, cx| {
            let (actions, _) = mpsc::channel(1);
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, preferences)
        });
        cx.update(|window, cx| shell.update(cx, |shell, cx| shell.toggle_usage(window, cx)));
        cx.run_until_parked();
        cx.simulate_keystrokes("2");
        cx.run_until_parked();
        assert!(cx.debug_bounds("usage-Memory").is_some());
        let error = cx.read(|cx| shell.read(cx).error.clone()).unwrap();
        assert!(
            error.starts_with("Could not save the usage indicator"),
            "{error}"
        );
    }
}
