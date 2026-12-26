//! The window's Usage screen: the shared view, and the figures it shows,
//! read while it is open.

use std::rc::Rc;
use std::time::Duration;

use clast_browser_sdk::{Endpoint, Stats};
use gpui::{
    App, Context, Entity, Focusable as _, KeyBinding, SharedString, Subscription, SvgRenderer,
    Task, Window, actions, div, prelude::*,
};
use tokio::sync::mpsc;
use tokio::time::timeout;

use super::home::{HomeWindow, NO_ANSWER, failure};
use super::replace_view;
use crate::sessions::POLL_EVERY;
use crate::ui::theme;
use crate::ui::usage::{UsageEvent, UsageView};
use crate::usage::{Options, Process, Reading, sample, sample_stats};

actions!(usage_window, [CloseUsage]);

const CONTEXT: &str = "UsageWindow";

pub(super) fn bind_keys(cx: &mut App) {
    cx.bind_keys(["ctrl-u", "escape"].map(|keys| KeyBinding::new(keys, CloseUsage, Some(CONTEXT))));
}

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
    selected: Option<String>,
    /// The keys that opened the screen are still down, and their repeats do
    /// not close it.
    held: bool,
    /// Why the last read or save failed.
    error: Option<SharedString>,
    _events: Subscription,
    _listener: Task<()>,
}

impl UsageWindow {
    /// `held` says that keys opened it, not the pointer.
    pub fn new(
        endpoint: Endpoint,
        tasks: tokio::runtime::Handle,
        svg: SvgRenderer,
        selected: Option<String>,
        held: bool,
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
                if let Some(dir) = &host.endpoint.state_dir
                    && let Err(error) = options.save(dir)
                {
                    host.error =
                        Some(format!("Could not save the usage indicator: {error}").into());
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
            held,
            error: None,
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
            .key_context(CONTEXT)
            .on_action(cx.listener(|host, _: &CloseUsage, window, cx| {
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
                    .flex()
                    .items_center()
                    .justify_between()
                    .border_b_1()
                    .border_color(theme::LINE)
                    .child(div().text_color(theme::FG_3).child("Usage"))
                    .child(gauge),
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
                    .flex()
                    .flex_col()
                    .child(self.view.clone()),
            )
    }
}
