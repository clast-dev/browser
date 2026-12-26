//! The window's Usage screen: the shared view, and the figures it shows,
//! read while it is open.

use std::rc::Rc;
use std::time::Duration;

use clast_browser_sdk::{Endpoint, Stats};
use gpui::{
    Context, Entity, Focusable as _, KeyDownEvent, Modifiers, SharedString, Subscription,
    SvgRenderer, Task, Window, div, prelude::*,
};
use tokio::sync::mpsc;
use tokio::time::timeout;

use super::home::{HomeWindow, NO_ANSWER, failure};
use super::replace_view;
use crate::sessions::{POLL_EVERY, SessionKey};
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
                Err(failure(&error, endpoint.state_dir.as_deref()))
            }
            Err(_) => Err(NO_ANSWER.into()),
        };
        updates.send(Update::Stats(stats)).ok();
    }
}

pub(super) struct UsageWindow {
    view: Entity<UsageView>,
    endpoint: Endpoint,
    tasks: tokio::runtime::Handle,
    svg: SvgRenderer,
    /// The session marked in the list the person came from.
    selected: Option<SessionKey>,
    /// Why the last read failed.
    error: Option<SharedString>,
    /// Why the gauge's options are not kept.
    unsaved: Option<SharedString>,
    _events: Subscription,
    _listener: Task<()>,
}

impl UsageWindow {
    pub fn new(
        endpoint: Endpoint,
        tasks: tokio::runtime::Handle,
        svg: SvgRenderer,
        selected: Option<SessionKey>,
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
        let events = cx.subscribe_in(&view, window, |host, _, event, window, cx| match event {
            UsageEvent::Toggle => host.close(window, cx),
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
            tasks,
            svg,
            selected,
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

    fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (endpoint, tasks) = (self.endpoint.clone(), self.tasks.clone());
        let (svg, selected) = (self.svg.clone(), self.selected.clone());
        replace_view(window, cx, |window, cx| {
            HomeWindow::new(endpoint, tasks, svg, selected, window, cx)
        });
    }
}

impl Render for UsageWindow {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let gauge = self
            .view
            .update(cx, |view, cx| view.gauge(None, cx).into_any_element());
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(theme::BG)
            .text_color(theme::FG)
            .text_size(theme::ui(theme::TEXT_SM))
            .on_key_down(cx.listener(|host, event: &KeyDownEvent, window, cx| {
                let stroke = &event.keystroke;
                let closes = match stroke.key.as_str() {
                    "escape" => !stroke.modifiers.modified(),
                    "u" => stroke.modifiers == Modifiers::control(),
                    _ => false,
                };
                // The keys that opened the screen may still be down.
                if closes && !event.is_held {
                    host.close(window, cx);
                    cx.stop_propagation();
                }
            }))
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
    use gpui::{Keystroke, TestAppContext, VisualTestContext};
    use gpui_component::Root;

    use super::super::shown;
    use super::*;

    /// The screen of a window whose service never answers: nothing drives
    /// the runtime.
    fn open(
        cx: &mut TestAppContext,
        state: &std::path::Path,
    ) -> (Entity<UsageWindow>, gpui::AnyWindowHandle) {
        cx.update(crate::ui::init);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let endpoint = Endpoint {
            socket: state.join("none"),
            state_dir: Some(state.to_owned()),
            token: None,
            host_token: None,
        };
        let svg = cx.update(|cx| cx.svg_renderer());
        let mut opened = None;
        let window = cx.add_window(|window, cx| {
            let tasks = runtime.handle().clone();
            let view = cx.new(|cx| UsageWindow::new(endpoint, tasks, svg, None, window, cx));
            opened = Some(view.clone());
            Root::new(view, window, cx)
        });
        // Its handle outlives this function.
        std::mem::forget(runtime);
        (opened.unwrap(), window.into())
    }

    fn press(cx: &mut VisualTestContext, keys: &'static str, is_held: bool) {
        cx.simulate_event(KeyDownEvent {
            keystroke: Keystroke::parse(keys).unwrap(),
            is_held,
            prefer_character_input: false,
        });
        cx.run_until_parked();
    }

    fn is_open(cx: &mut VisualTestContext) -> bool {
        cx.update(|window, cx| {
            let root = window.root::<Root>().flatten().unwrap();
            shown::<UsageWindow>(root.into(), cx).is_some()
        })
    }

    #[gpui::test]
    fn the_keys_that_open_the_screen_close_it_only_when_pressed_again(cx: &mut TestAppContext) {
        for keys in ["ctrl-u", "escape"] {
            let state = tempfile::tempdir().unwrap();
            let (_, window) = open(cx, state.path());
            let cx = &mut VisualTestContext::from_window(window, cx);
            press(cx, "ctrl-u", true);
            press(cx, "u", false);
            assert!(is_open(cx), "a repeat, and U alone");
            press(cx, keys, false);
            assert!(!is_open(cx), "{keys}");
        }
    }

    #[gpui::test]
    fn a_failed_save_stays_until_one_works(cx: &mut TestAppContext) {
        let state = tempfile::tempdir().unwrap();
        // A folder in the place of the file.
        let file = state.path().join("usage-indicator");
        std::fs::create_dir(&file).unwrap();
        let (view, window) = open(cx, state.path());
        let cx = &mut VisualTestContext::from_window(window, cx);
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
