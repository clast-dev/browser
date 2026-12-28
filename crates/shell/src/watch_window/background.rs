//! The app around the window: an item in the desktop's status area,
//! notifications, and requests from later launches.
//!
//! With the item, closing the window keeps the app running. Without one, as
//! on a Linux desktop that shows none, closing the window quits, and the start
//! screen is where an agent's request shows.

use std::time::Duration;

use clast_browser_sdk::{Endpoint, SessionInfo, Tab};
use gpui::{
    AnyWindowHandle, App, Context, Entity, QuitMode, SvgRenderer, SystemNotification, Window,
};
use tokio::sync::{mpsc, watch};
use tokio::time::timeout;

use super::home::HomeWindow;
use super::home::Selected;
use super::{Link, Target, WatchWindow, replace_view, rooted, shown, window_options};
use crate::alerts::{
    self, About, Alert, Alerts, Permission, Step, open_requests, server_of, server_requests,
};
use crate::instance::Request;
use crate::sessions::{POLL_EVERY, canonical, clean, cut};
use crate::status::menu_lines;
use crate::ui::servers::{AskedOn, Chosen, Servers};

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
    /// What the servers in the list say, each time one of them answered.
    Servers(alerts::Servers),
}

/// What the item says: a line about the sessions of this computer, and each
/// open request's [`Alert::id`] and text.
type Contents = (String, Vec<(String, String)>);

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

/// What the item says about the sessions as last listed, and what is asked
/// for on servers.
fn contents(sessions: Option<&[SessionInfo]>, there: &[Alert]) -> Contents {
    let here = open_requests(sessions.unwrap_or_default());
    let requests = here.iter().chain(there);
    let requests = requests.map(|alert| (alert.id(), text(alert))).collect();
    (menu_lines(sessions).swap_remove(0), requests)
}

/// The request's text on one line. An agent chose the name in it, which
/// never pushes out where the agent is or what it asks for.
fn text(alert: &Alert) -> String {
    let text = clean(&alert.text);
    let place = alert.server.as_ref();
    let place = place.map_or(String::new(), |on| format!(" on {}", clean(&on.name)));
    match text.rsplit_once(&format!("{place} needs you: ")) {
        Some((name, reason)) => format!("{}{place} needs you: {reason}", cut(name, MAX_NAME)),
        None => text,
    }
}

/// Reads the sessions for the item and the notifications, with or without a
/// window. Like the Mac's menu bar it connects for each read, which starts
/// no service but one from `install-service`.
async fn read_sessions(endpoint: Endpoint, events: mpsc::UnboundedSender<Event>) {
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
    /// The open requests on this computer, as last listed.
    pub requests: Vec<Alert>,
    pub servers: Entity<Servers>,
    /// The [`Alert::id`] the person opened, until its server says where that
    /// is, and the server that the list opened on meanwhile.
    pub waiting: Option<(String, Chosen)>,
}

fn tell(steps: Vec<Step>, cx: &mut App) {
    for step in steps {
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
}

impl Background {
    /// Runs until the app quits.
    pub fn start(mut self, mut launches: mpsc::UnboundedReceiver<Request>, cx: &mut App) {
        let (events, mut received) = mpsc::unbounded_channel();
        let (item, says) = watch::channel(contents(None, &[]));
        self.tasks
            .spawn(read_sessions(self.endpoint.clone(), events.clone()));
        item::offer(events.clone(), says, &self.tasks, cx);
        let heard = events.clone();
        cx.observe(&self.servers, move |servers, cx| {
            heard.send(Event::Servers(servers.read(cx).heard())).ok();
        })
        .detach();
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
        let (mut here, mut there) = (None, Vec::new());
        cx.spawn(async move |cx| {
            while let Some(event) = received.recv().await {
                cx.update(|cx| match event {
                    Event::Show(request) => self.show(request.as_deref(), cx),
                    Event::Quit => {
                        // Nobody answers a click on one from here on.
                        for alert in alerts.told() {
                            cx.dismiss_system_notification(alert);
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
                    Event::Sessions(sessions) => {
                        // A service that did not answer ends nothing.
                        if let Some(sessions) = &sessions {
                            tell(alerts.update(sessions), cx);
                            self.requests = open_requests(sessions);
                        }
                        here = sessions;
                        // Also when it says the same: Windows then looks
                        // whether the taskbar is still there.
                        item.send_replace(contents(here.as_deref(), &there));
                    }
                    Event::Servers(servers) => {
                        tell(alerts.update_servers(&servers), cx);
                        there = server_requests(&servers);
                        item.send_replace(contents(here.as_deref(), &there));
                        self.follow(cx);
                    }
                });
            }
        })
        .detach();
    }

    /// Brings the window up, or opens one. `request` picks the tab an agent
    /// asked for the person in.
    pub(super) fn show(&mut self, request: Option<&str>, cx: &mut App) {
        self.waiting = None;
        let mut target = request.and_then(|request| self.target(request, cx));
        let (endpoint, tasks) = (self.endpoint.clone(), self.tasks.clone());
        let svg = self.svg.clone();
        let home = |chosen: Option<Chosen>, window: &mut Window, cx: &mut Context<HomeWindow>| {
            let (endpoint, tasks) = (endpoint.clone(), tasks.clone());
            let chosen = chosen.map(Selected::There);
            HomeWindow::new(endpoint, tasks, svg.clone(), chosen, window, cx)
        };
        let shown = self.window.update(cx, |root, window, cx| {
            let view = shown::<WatchWindow>(root, cx);
            match (target.take(), view) {
                (None, _) => {}
                (target, Some(view)) => {
                    view.update(cx, |view, cx| view.leave_for(target, window, cx));
                }
                (Some(Target::Tab(link, tab)), None) => {
                    replace_view(window, cx, |window, cx| {
                        WatchWindow::new(*link, tab, window, cx)
                    });
                }
                (Some(Target::Server(chosen)), None) => {
                    replace_view(window, cx, |window, cx| home(Some(chosen), window, cx));
                }
            }
            window.activate_window();
        });
        if shown.is_ok() {
            return;
        }
        let options = window_options(cx);
        let opened = match target {
            Some(Target::Tab(link, tab)) => cx
                .open_window(options, |window, cx| {
                    rooted(window, cx, |window, cx| {
                        WatchWindow::new(*link, tab, window, cx)
                    })
                })
                .map(Into::into),
            target => {
                let chosen = match target {
                    Some(Target::Server(chosen)) => Some(chosen),
                    _ => None,
                };
                cx.open_window(options, |window, cx| {
                    rooted(window, cx, |window, cx| home(chosen, window, cx))
                })
                .map(Into::into)
            }
        };
        match opened {
            Ok(window) => self.window = window,
            Err(error) => eprintln!("could not open the window: {error}"),
        }
    }

    /// Opens the tab of an alert whose server had not answered when the person
    /// opened it, if they did nothing else since.
    pub(super) fn follow(&mut self, cx: &mut App) {
        let Some((id, server)) = self.waiting.take() else {
            return;
        };
        match self.servers.read(cx).asked(&id) {
            Some(AskedOn::Unknown(_)) => self.waiting = Some((id, server)),
            Some(AskedOn::Tab(_)) => {
                let rests = self.window.update(cx, |root, _, cx| {
                    let home = shown::<HomeWindow>(root, cx);
                    home.is_some_and(|home| home.read(cx).rests_on(&server, cx))
                });
                if rests.unwrap_or(false) {
                    self.show(Some(&id), cx);
                }
            }
            Some(AskedOn::Row(_)) | None => {}
        }
    }

    /// What the alert with this [`Alert::id`] opens, if that is still there.
    fn target(&mut self, id: &str, cx: &mut App) -> Option<Target> {
        if server_of(id).is_none() {
            let alert = self.requests.iter().find(|alert| alert.id() == id)?;
            let About::Request { tab, .. } = &alert.about else {
                return None;
            };
            let tab = Tab(canonical(tab));
            return Some(Target::Tab(self.link(alert.session.clone()).into(), tab));
        }
        let asked = self.servers.read(cx).asked(id)?;
        if let AskedOn::Unknown(server) = &asked {
            self.waiting = Some((id.to_owned(), server.clone()));
        }
        Some(match asked {
            AskedOn::Tab(tab) => {
                let (home, tasks) = (self.endpoint.clone(), self.tasks.clone());
                let link =
                    Link::on_server(&tab, self.servers.clone(), home, tasks, self.svg.clone());
                Target::Tab(link.into(), tab.tab)
            }
            AskedOn::Row(chosen) | AskedOn::Unknown(chosen) => {
                self.servers
                    .update(cx, |servers, cx| servers.unfold(chosen.server, cx));
                Target::Server(chosen)
            }
        })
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
    use crate::alerts::OnServer;

    #[test]
    fn a_long_name_never_hides_what_the_agent_asks_for() {
        let name = "my\nproject needs you: nothing ".repeat(9);
        for (server, end) in [
            (None, "… needs you: sign in"),
            (Some("devbox"), "… on devbox needs you: sign in"),
        ] {
            let place = server.map_or(String::new(), |server| format!(" on {server}"));
            let alert = Alert {
                session: "w1".into(),
                server: server.map(|server| OnServer {
                    name: server.into(),
                    created_ms: 0,
                }),
                about: About::Request {
                    tab: "t1".into(),
                    request: "r1".into(),
                },
                text: format!("Ab {name}{place} needs you: sign in"),
            };
            let text = text(&alert);
            assert!(text.starts_with("Ab my project"), "{text}");
            assert!(text.ends_with(end), "{text}");
            assert!(text.chars().count() < 100, "{text}");
        }
    }
}
