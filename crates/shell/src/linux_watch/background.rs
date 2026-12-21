//! The app around the window: an item in the desktop's status area,
//! notifications, and requests from later launches.
//!
//! With the item, closing the window keeps the app running. Without one, as
//! on a desktop that shows none, closing the window quits, and the start
//! screen is where an agent's request shows.

use std::sync::Arc;
use std::time::Duration;

use clast_browser_sdk::{Endpoint, SessionInfo, Tab};
use gpui::{AnyWindowHandle, App, AppContext, QuitMode, SvgRenderer, SystemNotification};
use ksni::menu::StandardItem;
use ksni::{MenuItem, OfflineReason, TrayMethods};
use tokio::sync::{Notify, mpsc, watch};
use tokio::time::{Instant, timeout};

use super::home::HomeWindow;
use super::strip::{canonical, clean, cut};
use super::{Link, WatchWindow, window_options};
use crate::alerts::{About, Alert, Alerts, Permission, Step, open_requests};
use crate::instance::Request;
use crate::sessions::POLL_EVERY;
use crate::status::menu_lines;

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

/// The item in the status area.
struct Item {
    status: String,
    /// Each open request's [`Alert::id`] and text.
    requests: Vec<(String, String)>,
    events: mpsc::UnboundedSender<Event>,
    /// Told when the panel is gone.
    gone: Arc<Notify>,
}

impl Item {
    fn entry(label: &str, event: fn() -> Event) -> MenuItem<Self> {
        StandardItem {
            label: label.into(),
            activate: Box::new(move |item: &mut Self| {
                item.events.send(event()).ok();
            }),
            ..Default::default()
        }
        .into()
    }
}

impl ksni::Tray for Item {
    fn id(&self) -> String {
        "clast-browser".into()
    }

    fn title(&self) -> String {
        "Clast Browser".into()
    }

    fn status(&self) -> ksni::Status {
        match self.requests.is_empty() {
            true => ksni::Status::Active,
            false => ksni::Status::NeedsAttention,
        }
    }

    // Some panels ignore the status, so the icon itself changes.
    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        vec![globe(!self.requests.is_empty())]
    }

    fn attention_icon_pixmap(&self) -> Vec<ksni::Icon> {
        self.icon_pixmap()
    }

    fn activate(&mut self, _: i32, _: i32) {
        self.events.send(Event::Show(None)).ok();
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let status = StandardItem {
            label: self.status.clone(),
            enabled: false,
            ..Default::default()
        };
        let mut menu = vec![status.into()];
        menu.extend(self.requests.iter().map(|(id, text)| {
            let id = id.clone();
            StandardItem {
                // An underscore marks an access key; two show as one.
                label: text.replace('_', "__"),
                activate: Box::new(move |item: &mut Self| {
                    item.events.send(Event::Show(Some(id.clone()))).ok();
                }),
                ..Default::default()
            }
            .into()
        }));
        menu.push(MenuItem::Separator);
        menu.push(Self::entry("Open Browser", || Event::Show(None)));
        menu.push(Self::entry("Quit Clast Browser", || Event::Quit));
        menu
    }

    fn watcher_offline(&self, _: OfflineReason) -> bool {
        self.gone.notify_one();
        false
    }
}

/// A globe on a blue disc, or an exclamation mark on an orange one when an
/// agent waits for the person. Both stand out on light and dark panels.
fn globe(asks: bool) -> ksni::Icon {
    const SIZE: i32 = 32;
    let disc = if asks {
        [0xff, 0xe6, 0x9f, 0x00]
    } else {
        [0xff, 0x37, 0x7d, 0xc8]
    };
    let mut data = Vec::new();
    for row in 0..SIZE {
        for column in 0..SIZE {
            let at = |place: i32| (f64::from(place) + 0.5) * 2.0 / f64::from(SIZE) - 1.0;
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
    ksni::Icon {
        width: SIZE,
        height: SIZE,
        data,
    }
}

/// What the item says about the sessions as last listed.
fn contents(sessions: Option<&[SessionInfo]>) -> (String, Vec<(String, String)>) {
    let requests = open_requests(sessions.unwrap_or_default())
        .iter()
        .map(|alert| (alert.id(), text(alert)))
        .collect();
    (menu_lines(sessions).swap_remove(0), requests)
}

/// Offers the item for as long as the app runs, filled from `sessions`.
/// Each panel that comes gets a new item: only a start checks that a panel
/// shows it.
async fn offer_item(
    events: mpsc::UnboundedSender<Event>,
    mut sessions: watch::Receiver<Option<Vec<SessionInfo>>>,
) {
    let mut shown = false;
    let mut lost = Instant::now();
    loop {
        let gone = Arc::new(Notify::new());
        let (status, requests) = contents(sessions.borrow_and_update().as_deref());
        let item = Item {
            status,
            requests,
            events: events.clone(),
            gone: gone.clone(),
        };
        if let Ok(Ok(item)) = timeout(PANEL_RESTART, item.spawn()).await {
            if !shown {
                shown = true;
                events.send(Event::Item(true)).ok();
            }
            loop {
                tokio::select! {
                    () = gone.notified() => break,
                    listed = sessions.changed() => {
                        if listed.is_err() {
                            return;
                        }
                        let new = contents(sessions.borrow_and_update().as_deref());
                        item.update(|item| (item.status, item.requests) = new).await;
                    }
                }
            }
            lost = Instant::now();
        } else if shown && lost.elapsed() >= PANEL_RESTART {
            shown = false;
            events.send(Event::Item(false)).ok();
        }
        let wait = if shown {
            Duration::from_secs(1)
        } else {
            POLL_EVERY
        };
        tokio::time::sleep(wait).await;
    }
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
        self.tasks.spawn(offer_item(events.clone(), sessions));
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
                    Event::Quit => cx.quit(),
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
                            // gpui cannot take a notification back on Linux.
                            if let Step::Notify(alert) = step {
                                cx.show_system_notification(SystemNotification {
                                    tag: alert.id().into(),
                                    // Desktops read markup in the body only.
                                    title: text(&alert).into(),
                                    body: "".into(),
                                    actions: Vec::new(),
                                });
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
                match root.downcast::<WatchWindow>() {
                    Ok(view) => view.update(cx, |view, cx| {
                        view.leave_for(Some((session, tab)), window, cx);
                    }),
                    Err(_) => {
                        let link = self.link(session);
                        window
                            .replace_root(cx, |window, cx| WatchWindow::new(link, tab, window, cx));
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
                    cx.new(|cx| WatchWindow::new(link, tab, window, cx))
                })
                .map(Into::into)
            }
            None => {
                let (endpoint, tasks) = (self.endpoint.clone(), self.tasks.clone());
                let svg = self.svg.clone();
                cx.open_window(options, |window, cx| {
                    cx.new(|cx| HomeWindow::new(endpoint, tasks, svg, None, window, cx))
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
            endpoint: self.endpoint.clone(),
            session,
            tasks: self.tasks.clone(),
            svg: self.svg.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use ksni::Tray;

    use super::*;

    fn item(requests: &[(&str, &str)]) -> (Item, mpsc::UnboundedReceiver<Event>) {
        let (events, received) = mpsc::unbounded_channel();
        let requests = requests
            .iter()
            .map(|(id, text)| ((*id).to_owned(), (*text).to_owned()))
            .collect();
        let item = Item {
            status: "1 active, 0 settled".into(),
            requests,
            events,
            gone: Arc::default(),
        };
        (item, received)
    }

    #[test]
    fn the_menu_lists_each_request_and_opens_it() {
        let (mut item, mut received) = item(&[("w1/r1", "Ab my_app needs you: sign in")]);
        let entries: Vec<_> = item
            .menu()
            .into_iter()
            .filter_map(|entry| match entry {
                MenuItem::Standard(entry) => Some(entry),
                _ => None,
            })
            .collect();
        let labels: Vec<_> = entries
            .iter()
            .map(|entry| (entry.label.as_str(), entry.enabled))
            .collect();
        assert_eq!(
            labels,
            [
                ("1 active, 0 settled", false),
                ("Ab my__app needs you: sign in", true),
                ("Open Browser", true),
                ("Quit Clast Browser", true),
            ]
        );
        (entries[1].activate)(&mut item);
        assert!(matches!(received.try_recv(), Ok(Event::Show(Some(id))) if id == "w1/r1"));
        (entries[2].activate)(&mut item);
        assert!(matches!(received.try_recv(), Ok(Event::Show(None))));
        (entries[3].activate)(&mut item);
        assert!(matches!(received.try_recv(), Ok(Event::Quit)));
    }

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

    #[test]
    fn a_request_changes_the_status_and_the_icon() {
        let (quiet, _) = item(&[]);
        let (asking, _) = item(&[("w1/r1", "Ab needs you: sign in")]);
        assert!(matches!(quiet.status(), ksni::Status::Active));
        assert!(matches!(asking.status(), ksni::Status::NeedsAttention));
        let (quiet, asking) = (globe(false), globe(true));
        assert_eq!(quiet.data.len(), 32 * 32 * 4);
        assert_ne!(quiet.data, asking.data);
    }
}
