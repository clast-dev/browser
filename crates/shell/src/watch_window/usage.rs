//! The window's Usage screen: the shared view, and the figures it shows,
//! read while it is open.

use std::rc::Rc;
use std::time::Duration;

use clast_browser_sdk::{Endpoint, Stats};
use gpui::{
    App, Context, Entity, EventEmitter, FocusHandle, Focusable, KeyDownEvent, Modifiers,
    SharedString, Subscription, Task, Window, div, prelude::*,
};
use tokio::sync::mpsc;
use tokio::time::timeout;

use super::screens::Closed;
use super::session_list::{NO_ANSWER, failure};
use crate::sessions::POLL_EVERY;
use crate::ui::theme;
use crate::ui::usage::{UsageEvent, UsageView};
use crate::usage::{Options, Process, Reading, sample, sample_stats};

enum Update {
    /// The app and the service, measured here.
    Local(Reading),
    /// The service's stats, or for the person why there are none.
    Stats(Result<(Stats, Reading), String>),
}

/// How long the service may take for its stats, which measure for a second.
const ANSWER_WITHIN: Duration = Duration::from_secs(5);

/// Measures until the screen is gone.
async fn measure(endpoint: Endpoint, updates: mpsc::UnboundedSender<Update>) {
    let mut service: Option<Process> = None;
    let mut ticks = tokio::time::interval(POLL_EVERY);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        ticks.tick().await;
        if updates.send(Update::Local(sample(service))).is_err() {
            return;
        }
        let read = tokio::select! {
            () = updates.closed() => return,
            read = timeout(ANSWER_WITHIN, sample_stats(&endpoint, service)) => read,
        };
        let stats = match read {
            Ok(Ok((stats, reading))) => {
                service = stats
                    .service
                    .as_ref()
                    .and_then(|process| Process::identify(process.pid));
                Ok((stats, reading))
            }
            Ok(Err(error)) => {
                service = None;
                Err(failure(&error, &endpoint))
            }
            Err(_) => Err(NO_ANSWER.into()),
        };
        updates.send(Update::Stats(stats)).ok();
    }
}

pub(super) struct UsageScreen {
    view: Entity<UsageView>,
    endpoint: Endpoint,
    /// Why the last read failed.
    error: Option<SharedString>,
    /// Why the gauge's options are not kept.
    unsaved: Option<SharedString>,
    _events: Subscription,
    _listener: Task<()>,
}

impl EventEmitter<Closed> for UsageScreen {}

impl Focusable for UsageScreen {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.view.focus_handle(cx)
    }
}

impl UsageScreen {
    pub fn new(
        endpoint: Endpoint,
        tasks: &tokio::runtime::Handle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        window.set_window_title("Clast Browser — Usage");
        let options = endpoint
            .state_dir
            .as_deref()
            .map(Options::load)
            .unwrap_or_default();
        let view = cx.new(|cx| {
            let mut view = UsageView::new(options, cx);
            view.closes = true;
            view
        });
        let events = cx.subscribe(&view, |host, _, event, cx| match event {
            UsageEvent::Toggle => cx.emit(Closed),
            UsageEvent::Save(options) => {
                if let Some(dir) = &host.endpoint.state_dir {
                    let failed = options.save(dir).err();
                    host.unsaved = failed
                        .map(|error| format!("Could not save the usage indicator: {error}").into());
                    cx.notify();
                }
            }
        });
        let (updates, mut updated) = mpsc::unbounded_channel();
        tasks.spawn(measure(endpoint.clone(), updates));
        let listener = cx.spawn(async move |this, cx| {
            while let Some(update) = updated.recv().await {
                if this.update(cx, |host, cx| host.take(update, cx)).is_err() {
                    break;
                }
            }
        });
        view.focus_handle(cx).focus(window, cx);
        Self {
            view,
            endpoint,
            error: None,
            unsaved: None,
            _events: events,
            _listener: listener,
        }
    }

    fn take(&mut self, update: Update, cx: &mut Context<Self>) {
        match update {
            Update::Local(reading) => self.view.update(cx, |view, cx| view.record(reading, cx)),
            Update::Stats(stats) => {
                let (stats, error) = match stats {
                    Ok((stats, reading)) => (Some((Rc::new(stats), reading)), None),
                    Err(error) => (None, Some(error.into())),
                };
                self.error = error;
                self.view.update(cx, |view, cx| view.show(stats, cx));
                cx.notify();
            }
        }
    }

    pub fn key_down(event: &KeyDownEvent, cx: &mut Context<Self>) {
        let stroke = &event.keystroke;
        let closes = match stroke.key.as_str() {
            "escape" => !stroke.modifiers.modified(),
            "u" => stroke.modifiers == Modifiers::control(),
            _ => false,
        };
        // The keys that opened the screen may still be down.
        if closes && !event.is_held {
            cx.emit(Closed);
            cx.stop_propagation();
        }
    }
}

impl Render for UsageScreen {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let gauge = self
            .view
            .update(cx, |view, cx| view.gauge(None, cx).into_any_element());
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(
                div()
                    .flex_none()
                    .min_h(theme::ui(44.))
                    .px(theme::ui(12.))
                    .flex()
                    .items_center()
                    .justify_between()
                    .border_b_1()
                    .border_color(theme::LINE)
                    .child(div().text_color(theme::FG_3).child("Usage"))
                    .child(gauge),
            )
            .children(
                [&self.error, &self.unsaved]
                    .into_iter()
                    .flatten()
                    .map(|error| {
                        div()
                            .flex_none()
                            .px(theme::ui(12.))
                            .py(theme::ui(8.))
                            .text_color(theme::NEGATIVE)
                            .child(error.clone())
                    }),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .child(self.view.clone()),
            )
    }
}

#[cfg(test)]
mod tests {
    use gpui::{TestAppContext, VisualTestContext};

    use super::super::leave::Target;
    use super::super::screens::Screen;
    use super::super::screens::tests::{press, start_page};
    use super::super::tests::frame;
    use super::*;

    fn usage(cx: &mut VisualTestContext) -> Option<Entity<UsageScreen>> {
        let frame = frame(cx);
        frame.read_with(cx, |frame, _| match &frame.screen.as_ref()?.screen {
            Screen::Usage(view) => Some(view.clone()),
            _ => None,
        })
    }

    fn open(cx: &mut VisualTestContext) -> Entity<UsageScreen> {
        frame(cx).update_in(cx, |frame, window, cx| {
            frame.go_to(Target::Usage, window, cx);
        });
        cx.run_until_parked();
        usage(cx).unwrap()
    }

    #[gpui::test]
    fn the_keys_that_open_the_screen_close_it_only_when_pressed_again(cx: &mut TestAppContext) {
        let state = tempfile::tempdir().unwrap();
        let window = start_page(cx, state.path());
        let cx = &mut VisualTestContext::from_window(window, cx);
        for keys in ["ctrl-u", "escape"] {
            open(cx);
            press(cx, "ctrl-u", true);
            press(cx, "u", false);
            assert!(usage(cx).is_some(), "a repeat, and U alone");
            press(cx, keys, false);
            assert!(usage(cx).is_none(), "{keys}");
        }
    }

    #[gpui::test]
    fn a_failed_save_stays_until_one_works(cx: &mut TestAppContext) {
        let state = tempfile::tempdir().unwrap();
        // A folder in the place of the file.
        let file = state.path().join("usage-indicator");
        std::fs::create_dir(&file).unwrap();
        let window = start_page(cx, state.path());
        let cx = &mut VisualTestContext::from_window(window, cx);
        let view = open(cx);
        press(cx, "3", false);
        let stats: Stats = serde_json::from_value(serde_json::json!({"sessions": []})).unwrap();
        view.update(cx, |host, cx| {
            host.take(Update::Stats(Err("no answer".into())), cx);
            assert!(host.error.is_some());
            host.take(Update::Stats(Ok((stats, sample(None)))), cx);
            assert!(host.error.is_none() && host.unsaved.is_some());
        });
        std::fs::remove_dir(&file).unwrap();
        press(cx, "2", false);
        view.update(cx, |host, _| assert!(host.unsaved.is_none()));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "Memory false\n");
    }
}
