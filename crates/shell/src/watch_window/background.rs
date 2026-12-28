//! The app around the window: an item in the desktop's status area,
//! notifications, and requests from later launches.
//!
//! With the item, closing the window keeps the app running. Without one, as
//! on a Linux desktop that shows none, closing the window quits, and the start
//! screen is where an agent's request shows.

use std::time::Duration;

use clast_browser_sdk::{Endpoint, SessionInfo, Tab};
use gpui::{AnyWindowHandle, App, QuitMode, SvgRenderer, SystemNotification};
use tokio::sync::{mpsc, watch};
use tokio::time::timeout;

use super::home::HomeWindow;
use super::{Link, WatchWindow, replace_view, rooted, shown, window_options};
use crate::alerts::{About, Alert, Alerts, Permission, Step, open_requests};
use crate::instance::Request;
use crate::sessions::{POLL_EVERY, canonical, clean, cut};
use crate::status::menu_lines;

#[cfg_attr(target_os = "linux", path = "background/linux.rs")]
#[cfg_attr(windows, path = "background/windows.rs")]
mod item;

/// Longer names of an agent's session end in an ellipsis.
const MAX_NAME: usize = 60;

/// How long the status area may be away, as while a panel restarts, before
/// the app counts as having no item.
const PANEL_RESTART: Duration = Duration::from_secs(10);

pub(super) enum Event {
    /// Show the window, on the request with this [`Alert::id`] if it is
    /// still open.
    Show(Option<String>),
    Quit,
    /// Whether the status area shows the item.
    Item(bool),
    /// `None` when the service did not answer.
    Sessions(Option<Vec<SessionInfo>>),
}

/// The width and height of [`icon`].
const ICON_SIZE: u32 = 32;

/// A globe on a blue disc, or an exclamation mark on an orange one when an
/// agent waits for the person. Both stand out on light and dark panels. RGBA.
fn icon(asks: bool) -> Vec<u8> {
    let disc = if asks {
        [0xe6, 0x9f, 0x00, 0xff]
    } else {
        [0x37, 0x7d, 0xc8, 0xff]
    };
    let mut data = Vec::new();
    for row in 0..ICON_SIZE {
        for column in 0..ICON_SIZE {
            let at = |place: u32| (f64::from(place) + 0.5) * 2.0 / f64::from(ICON_SIZE) - 1.0;
            let (x, y) = (at(column), at(row));
            // An ellipse through both poles is a meridian.
            let meridian = (x / 0.45).hypot(y / 0.8);
            let line = if asks {
                x.abs() < 0.13 && ((-0.65..0.2).contains(&y) || (0.38..0.64).contains(&y))
            } else {
                x.hypot(y) < 0.8
                    && (x.abs() < 0.06 || y.abs() < 0.06 || (meridian - 1.0).abs() < 0.12)
            };
            data.extend(match (x.hypot(y) < 0.97, line) {
                (false, _) => [0; 4],
                (true, true) => [0xff; 4],
                (true, false) => disc,
            });
        }
    }
    data
}

/// What the item says about the sessions as last listed.
fn contents(sessions: Option<&[SessionInfo]>) -> (String, Vec<(String, String)>) {
    let requests = open_requests(sessions.unwrap_or_default())
        .iter()
        .map(|alert| (alert.id(), text(alert)))
        .collect();
    (menu_lines(sessions).swap_remove(0), requests)
}

/// The request's text on one line. An agent chose the name in it, which
/// never pushes out what the agent asks for.
fn text(alert: &Alert) -> String {
    let text = clean(&alert.text);
    match text.rsplit_once(" needs you: ") {
        Some((name, reason)) => format!("{} needs you: {reason}", cut(name, MAX_NAME)),
        None => text,
    }
}

/// Reads the sessions for the item and the notifications, with or without a
/// window. Like the Mac's menu bar it connects for each read, which starts
/// no service but one from `install-service`.
async fn read_sessions(
    endpoint: Endpoint,
    events: mpsc::UnboundedSender<Event>,
    listed: watch::Sender<Option<Vec<SessionInfo>>>,
) {
    let mut ticks = tokio::time::interval(POLL_EVERY);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        ticks.tick().await;
        let sessions = timeout(POLL_EVERY, endpoint.list_sessions())
            .await
            .ok()
            .and_then(Result::ok);
        let sessions = sessions.map(|mut sessions| {
            sessions.retain(|session| !super::own::is_own(session));
            sessions
        });
        listed.send_replace(sessions.clone());
        if events.send(Event::Sessions(sessions)).is_err() {
            return;
        }
    }
}

/// The app that later launches hand their request to.
pub(super) struct Background {
    pub endpoint: Endpoint,
    pub tasks: tokio::runtime::Handle,
    pub svg: SvgRenderer,
    pub window: AnyWindowHandle,
    /// The open requests, as last listed.
    pub requests: Vec<Alert>,
}

impl Background {
    /// Runs until the app quits.
    pub fn start(mut self, mut launches: mpsc::UnboundedReceiver<Request>, cx: &mut App) {
        let (events, mut received) = mpsc::unbounded_channel();
        let (listed, sessions) = watch::channel(None);
        self.tasks
            .spawn(read_sessions(self.endpoint.clone(), events.clone(), listed));
        item::offer(events.clone(), sessions, &self.tasks, cx);
        let launched = events.clone();
        self.tasks.spawn(async move {
            while launches.recv().await.is_some() {
                launched.send(Event::Show(None)).ok();
            }
        });
        cx.on_system_notification_response(move |response, _| {
            events
                .send(Event::Show(Some(response.tag.to_string())))
                .ok();
        });
        // The desktop needs no permission. Without a notification service
        // the start screen and the item still show each request.
        let mut alerts = Alerts::new(Permission::Granted);
        cx.spawn(async move |cx| {
            while let Some(event) = received.recv().await {
                cx.update(|cx| match event {
                    Event::Show(request) => self.show(request.as_deref(), cx),
                    Event::Quit => {
                        // Nobody answers a click on one from here on.
                        for alert in &self.requests {
                            cx.dismiss_system_notification(&alert.id());
                        }
                        cx.quit();
                    }
                    Event::Item(true) => cx.set_quit_mode(QuitMode::Explicit),
                    Event::Item(false) => {
                        cx.set_quit_mode(QuitMode::LastWindowClosed);
                        if cx.windows().is_empty() {
                            cx.quit();
                        }
                    }
                    // A service that did not answer ends nothing.
                    Event::Sessions(None) => {}
                    Event::Sessions(Some(sessions)) => {
                        for step in alerts.update(&sessions) {
                            match step {
                                Step::Notify(alert) => {
                                    cx.show_system_notification(SystemNotification {
                                        tag: alert.id().into(),
                                        // Desktops read markup in the body only.
                                        title: text(&alert).into(),
                                        body: "".into(),
                                        actions: Vec::new(),
                                    });
                                }
                                // Does nothing on Linux: gpui cannot take one back there.
                                Step::Withdraw(id) => cx.dismiss_system_notification(&id),
                                Step::Ask | Step::Banner(_) => {}
                            }
                        }
                        self.requests = open_requests(&sessions);
                    }
                });
            }
        })
        .detach();
    }

    /// Brings the window up, or opens one. `request` picks the tab an agent
    /// asked for the person in.
    fn show(&mut self, request: Option<&str>, cx: &mut App) {
        let target = self
            .requests
            .iter()
            .find(|alert| Some(alert.id().as_str()) == request);
        let target = target.and_then(|alert| match &alert.about {
            About::Request { tab, .. } => Some((alert.session.clone(), Tab(canonical(tab)))),
            _ => None,
        });
        let shown = self.window.update(cx, |root, window, cx| {
            if let Some((session, tab)) = target.clone() {
                match shown::<WatchWindow>(root, cx) {
                    Some(view) => view.update(cx, |view, cx| {
                        view.leave_for(Some((session, tab)), window, cx);
                    }),
                    None => {
                        let link = self.link(session);
                        replace_view(window, cx, |window, cx| {
                            WatchWindow::new(link, tab, window, cx)
                        });
                    }
                }
            }
            window.activate_window();
        });
        if shown.is_ok() {
            return;
        }
        let options = window_options(cx);
        let opened = match target {
            Some((session, tab)) => {
                let link = self.link(session);
                cx.open_window(options, |window, cx| {
                    rooted(window, cx, |window, cx| {
                        WatchWindow::new(link, tab, window, cx)
                    })
                })
                .map(Into::into)
            }
            None => {
                let (endpoint, tasks) = (self.endpoint.clone(), self.tasks.clone());
                let svg = self.svg.clone();
                cx.open_window(options, |window, cx| {
                    rooted(window, cx, |window, cx| {
                        HomeWindow::new(endpoint, tasks, svg, None, window, cx)
                    })
                })
                .map(Into::into)
            }
        };
        match opened {
            Ok(window) => self.window = window,
            Err(error) => eprintln!("could not open the window: {error}"),
        }
    }

    fn link(&self, session: String) -> Link {
        Link {
            home: self.endpoint.clone(),
            server: None,
            session,
            created_ms: None,
            own: false,
            tasks: self.tasks.clone(),
            svg: self.svg.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_name_never_hides_what_the_agent_asks_for() {
        let name = "my\nproject needs you: nothing ".repeat(9);
        let alert = Alert {
            session: "w1".into(),
            about: About::Request {
                tab: "t1".into(),
                request: "r1".into(),
            },
            text: format!("Ab {name} needs you: sign in"),
        };
        let text = text(&alert);
        assert!(text.starts_with("Ab my project"), "{text}");
        assert!(text.ends_with("… needs you: sign in"), "{text}");
        assert!(text.chars().count() < 90, "{text}");
    }
}
