//! What the sidebar's list of this computer's sessions shows: the service's
//! answers, and the person's changes on their way to it.

use std::io::ErrorKind;
use std::rc::Rc;
use std::time::{Duration, Instant};

use clast_browser_os::local;
use clast_browser_sdk::{Client, Endpoint, Error, SessionInfo, Stats};
use gpui::{Context, Task};
use tokio::sync::mpsc;
use tokio::time::timeout;

use super::browser_window::BrowserWindow;
use super::session_tabs::next_poll;
use super::{connect_driver, own};
use crate::sessions::{Change, POLL_EVERY, lost};
use crate::usage::sample_stats;
use crate::watched_input::connection_message;

pub(super) const NOT_RUNNING: &str =
    "The browser service is not running. It starts when an agent needs it.";
pub(super) const OTHER_STATE_DIR: &str = "The files of this browser service are not where this window looks. Quit Clast Browser and start it again with CLAST_BROWSER_STATE_DIR set to the service's state directory.";
pub(super) const NO_ANSWER: &str = "The browser service does not answer.";
const NOT_STARTED: &str = "Could not start the browser service:";
const LOST: &str = "The connection to the browser service was lost.";
const RECONNECTED: &str = "The connection to the browser service was lost. Try again.";

/// How long the service may take for its stats or one change.
const ANSWER_WITHIN: Duration = Duration::from_secs(5);

/// Why there is no list, for the person.
pub(super) fn failure(error: &Error, endpoint: &Endpoint) -> String {
    let no_token = || {
        let dir = endpoint.state_dir.as_ref();
        dir.is_some_and(|dir| !dir.join("owner-token").exists())
    };
    let stopped = matches!(error, Error::Io(error) if matches!(
        error.kind(),
        ErrorKind::ConnectionRefused | ErrorKind::NotFound
    ));
    match error {
        // A service writes its token before it listens: look again after it
        // answered, as it may just have started.
        _ if no_token() && local::answers(&endpoint.socket) && no_token() => OTHER_STATE_DIR.into(),
        // A service that never ran has written no owner token either.
        _ if stopped || no_token() => NOT_RUNNING.into(),
        // The next poll says more.
        _ if lost(error) => LOST.into(),
        _ => connection_message(error).map_or_else(|| error.to_string(), str::to_owned),
    }
}

/// Why the service did not start, for the person. [`failure`] would say that
/// one that never ran is not running.
pub(super) fn start_failure(error: &Error, endpoint: &Endpoint) -> String {
    let why = failure(error, endpoint);
    match error {
        _ if why == OTHER_STATE_DIR => why,
        Error::Protocol(why) => format!("{NOT_STARTED} {why}"),
        Error::File { .. } | Error::Binary(_) => format!("{NOT_STARTED} {error}"),
        _ if why == NOT_RUNNING => format!("{NOT_STARTED} {error}"),
        _ => why,
    }
}

/// The sessions, or for the person why there is no list.
type Listing = Result<Vec<SessionInfo>, String>;

/// Numbers the connections to the service. A session's id means the same
/// session only on the connection that listed it: a restarted service gives
/// the ids to others.
pub(super) type Connection = u64;

enum Update {
    /// The sessions, from this connection.
    Listed(Connection, Listing),
    /// What the sessions cost, and when that was read; `None` when the
    /// service did not say.
    Stats(Option<(Stats, Instant)>),
    /// The service's answer to a change, with why it refused.
    Changed(Change, Option<String>),
}

/// Reads the sessions while the window is open, and asks the service for the
/// person's changes in their order. It starts no service; one from
/// `install-service` starts on the connection. A change asked for before the
/// window went still reaches the service.
async fn serve_sessions(
    endpoint: Endpoint,
    mut asked: mpsc::UnboundedReceiver<(Connection, Change)>,
    updates: mpsc::UnboundedSender<Update>,
) {
    let mut client: Option<Client> = None;
    let mut connection = 0;
    let mut wait = Duration::ZERO;
    let mut slow = false;
    let mut last = None;
    loop {
        tokio::select! {
            biased;
            ask = asked.recv() => {
                let Some((from, change)) = ask else { return };
                let error = match client.as_mut().filter(|_| from == connection) {
                    None => Some(RECONNECTED.into()),
                    Some(open) => match timeout(ANSWER_WITHIN, change.run(open)).await {
                        Ok(done) => done.err(),
                        Err(_) => {
                            // Its answer may still come, on this connection.
                            client = None;
                            Some(NO_ANSWER.into())
                        }
                    },
                };
                updates.send(Update::Changed(change, error)).ok();
                wait = Duration::ZERO;
                continue;
            }
            () = tokio::time::sleep(wait) => {}
        }
        connection += Connection::from(client.is_none());
        let listed = timeout(Duration::from_secs(3), async {
            connect_driver(&mut client, &endpoint)
                .await?
                .browser()
                .list_sessions()
                .await
        })
        .await;
        wait = next_poll(wait, matches!(listed, Ok(Ok(_))));
        let listing = match listed {
            Ok(Ok(sessions)) => Ok(own::agents_only(&endpoint, sessions).await),
            Ok(Err(error)) => {
                client = None;
                Err(failure(&error, &endpoint))
            }
            Err(_) => {
                client = None;
                // One slow answer, as while a browser starts, keeps the list.
                if !std::mem::replace(&mut slow, true) {
                    continue;
                }
                Err(NO_ANSWER.into())
            }
        };
        slow = false;
        let listing = match listing {
            // Installed, it cannot start: say so, not that it went away.
            Err(why) => Err(match endpoint.installed_service_problem().await {
                Some(problem) => problem.to_string(),
                None => why,
            }),
            listed => listed,
        };
        let listed = Some((connection, listing));
        // While there is no list, the number says nothing.
        let same = match (&last, &listed) {
            (Some((_, Err(before))), Some((_, Err(now)))) => before == now,
            (last, listed) => last == listed,
        };
        if !same && let Some((connection, listing)) = listed.clone() {
            updates.send(Update::Listed(connection, listing)).ok();
            last = listed;
        }
    }
}

/// Reads what the sessions cost while the window is open.
async fn poll_stats(endpoint: Endpoint, updates: mpsc::UnboundedSender<Update>) {
    let mut ticks = tokio::time::interval(POLL_EVERY);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        ticks.tick().await;
        let read = tokio::select! {
            () = updates.closed() => return,
            read = timeout(ANSWER_WITHIN, sample_stats(&endpoint, None)) => read,
        };
        let stats = read.ok().and_then(Result::ok);
        let stats = stats.map(|(stats, reading)| (stats, reading.at));
        updates.send(Update::Stats(stats)).ok();
    }
}

/// Reads the sessions for as long as the window is open. The last of the two
/// feeds the answers in.
pub(super) fn listen(
    endpoint: &Endpoint,
    tasks: &tokio::runtime::Handle,
    cx: &mut Context<BrowserWindow>,
) -> (mpsc::UnboundedSender<(Connection, Change)>, Task<()>) {
    let (updates, mut updated) = mpsc::unbounded_channel();
    let (asks, asked) = mpsc::unbounded_channel();
    tasks.spawn(poll_stats(endpoint.clone(), updates.clone()));
    tasks.spawn(serve_sessions(endpoint.clone(), asked, updates));
    let listener = cx.spawn(async move |this, cx| {
        while let Some(update) = updated.recv().await {
            if this.update(cx, |view, cx| view.take(update, cx)).is_err() {
                break;
            }
        }
    });
    (asks, listener)
}

impl BrowserWindow {
    /// As if the service listed these.
    #[cfg(test)]
    pub(super) fn list(&mut self, sessions: Vec<SessionInfo>, cx: &mut Context<Self>) {
        self.take(Update::Listed(1, Ok(sessions)), cx);
    }

    fn take(&mut self, update: Update, cx: &mut Context<Self>) {
        let sidebar = self.sidebar.clone();
        let sessions = sidebar.read(cx).sessions().clone();
        match update {
            Update::Listed(connection, listing) => {
                let (list, message) = match listing {
                    Ok(list) => (Some(list), None),
                    Err(message) => (None, Some(message.into())),
                };
                sidebar.update(cx, |view, cx| {
                    if message.is_some() {
                        // The message says why nothing works now.
                        view.refused = None;
                    }
                    view.message = message;
                    cx.notify();
                });
                let answers = list.is_some();
                let before = std::mem::replace(&mut self.connection, connection);
                sessions.update(cx, |view, cx| {
                    // Stats read while the first one opened stay.
                    if before != 0 && before != connection {
                        view.disconnect(cx);
                    }
                    view.acts = answers;
                    view.set_list(list, cx);
                });
                cx.notify();
            }
            Update::Stats(stats) => sessions.update(cx, |view, cx| {
                view.show_stats(stats.map(|(stats, at)| (Rc::new(stats), at)), cx);
            }),
            Update::Changed(change, None) => sessions.update(cx, |view, cx| {
                view.done(&change);
                cx.notify();
            }),
            Update::Changed(change, Some(error)) => {
                sessions.update(cx, |view, cx| view.failed(&change, cx));
                sidebar.update(cx, |view, cx| {
                    view.refused = Some(error.into());
                    cx.notify();
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use gpui::prelude::*;
    use gpui::{
        Entity, KeyDownEvent, Keystroke, Modifiers, MouseButton, SharedString, TestAppContext,
        VisualTestContext, point, px, size,
    };
    use gpui_component::Root;

    use super::super::tests::{frame, stops_listening};
    use super::*;
    use crate::servers::{Answer, Failure, Server};
    use crate::sessions::SessionKey;
    use crate::ui::servers::{Servers, ServersView, set_app_servers};
    use crate::ui::sessions::SessionsView;
    use crate::ui::sidebar::Selected;
    use crate::ui::theme;

    fn endpoint(state: &Path) -> Endpoint {
        Endpoint {
            socket: state.join("none"),
            state_dir: Some(state.to_owned()),
            token: None,
            host_token: None,
        }
    }

    #[test]
    fn a_service_that_does_not_run_is_told_apart_from_one_that_fails() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = endpoint(dir.path());
        let missing = Error::Protocol("no owner token".into());
        assert_eq!(failure(&missing, &endpoint), NOT_RUNNING);
        let closed = Error::Io(ErrorKind::PermissionDenied.into());
        assert_eq!(failure(&closed, &endpoint), NOT_RUNNING);
        assert_eq!(
            start_failure(&closed, &endpoint),
            format!("{NOT_STARTED} {closed}")
        );
        std::fs::write(dir.path().join("owner-token"), "t").unwrap();
        assert_eq!(failure(&missing, &endpoint), missing.to_string());
        let refused = Error::Io(ErrorKind::ConnectionRefused.into());
        assert_eq!(failure(&refused, &endpoint), NOT_RUNNING);
        let broken = Error::Io(ErrorKind::BrokenPipe.into());
        assert_eq!(failure(&broken, &endpoint), LOST);
        let taken = std::io::Error::new(ErrorKind::PermissionDenied, "another account listens");
        let told = failure(&Error::Io(taken), &endpoint);
        assert!(told.contains("another account listens"), "{told}");
    }

    #[tokio::test]
    async fn a_service_with_another_state_directory_is_told_apart_from_none() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = endpoint(dir.path());
        let missing = endpoint.list_sessions().await.unwrap_err();
        assert_eq!(failure(&missing, &endpoint), NOT_RUNNING);
        let service = local::listen(&endpoint.socket).unwrap();
        assert_eq!(failure(&missing, &endpoint), OTHER_STATE_DIR);
        assert_eq!(start_failure(&missing, &endpoint), OTHER_STATE_DIR);
        drop(service);
        stops_listening(&endpoint.socket).await;
        assert_eq!(failure(&missing, &endpoint), NOT_RUNNING);
    }

    /// The sessions on this computer.
    fn on_computer<'a>(home: &BrowserWindow, cx: &'a gpui::App) -> &'a SessionsView {
        home.sidebar.read(cx).sessions().read(cx)
    }

    /// The servers, and the sessions there.
    fn on_servers<'a>(home: &BrowserWindow, cx: &'a gpui::App) -> &'a ServersView {
        home.sidebar.read(cx).servers().read(cx)
    }

    /// Gives the list the keys, and opens it over the page in a narrow window.
    fn enter(home: &Entity<BrowserWindow>, cx: &mut VisualTestContext) {
        home.update_in(cx, |home, window, cx| {
            home.sidebar.update(cx, |view, cx| view.enter(window, cx));
        });
        cx.run_until_parked();
    }

    /// Makes the window as narrow as it gets.
    fn narrow(home: &Entity<BrowserWindow>, height: gpui::Pixels, cx: &mut VisualTestContext) {
        cx.simulate_resize(size(px(420.), height));
        cx.run_until_parked();
        enter(home, cx);
    }

    fn refused(home: &Entity<BrowserWindow>, cx: &mut VisualTestContext) -> Option<SharedString> {
        home.read_with(cx, |home, cx| home.sidebar.read(cx).refused.clone())
    }

    fn watches(home: &Entity<BrowserWindow>, cx: &mut VisualTestContext) -> bool {
        home.read_with(cx, |home, _| home.agent().is_some())
    }

    /// The window as the person comes back from watching `w1`, and what the
    /// service lists: `w1` alone. The list has the keys.
    fn open(
        cx: &mut TestAppContext,
    ) -> (
        Entity<BrowserWindow>,
        Vec<SessionInfo>,
        &mut VisualTestContext,
    ) {
        cx.update(crate::ui::init);
        let state = tempfile::tempdir().unwrap();
        // Nothing drives the runtime, so the service never answers.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let endpoint = endpoint(state.path());
        let svg = cx.update(|cx| cx.svg_renderer());
        let mut home = None;
        let (_, window) = cx.add_window_view(|window, cx| {
            let tasks = runtime.handle().clone();
            let left = Some(Selected::Here(SessionKey {
                id: "w1".into(),
                created_ms: 0,
            }));
            let view = cx.new(|cx| BrowserWindow::new(endpoint, tasks, svg, None, window, cx));
            view.update(cx, |view, cx| {
                view.sidebar.update(cx, |view, cx| view.choose(left, cx));
            });
            home = Some(view.clone());
            Root::new(view, window, cx)
        });
        // Dropping it here would end tasks of the window still open.
        std::mem::forget(runtime);
        let sessions = serde_json::from_value(serde_json::json!([{
            "id": "w1", "created_ms": 0, "agents": 1, "tabs": 1, "provenance": "explicit",
            "state": "active", "engine": "chromium", "mode": "headless", "open_tabs": ["t1"],
        }]))
        .unwrap();
        let home = home.unwrap();
        enter(&home, window);
        (home, sessions, window)
    }

    #[gpui::test]
    fn the_keys_end_a_session_take_it_back_and_watch_it(cx: &mut TestAppContext) {
        let (home, sessions, cx) = open(cx);
        let (asks, mut asked) = mpsc::unbounded_channel();
        home.update(cx, |home, cx| {
            home.asks = asks;
            home.take(Update::Listed(3, Ok(sessions.clone())), cx);
        });
        let press = |cx: &mut VisualTestContext, keys: &'static str| {
            cx.simulate_event(KeyDownEvent {
                keystroke: Keystroke::parse(keys).unwrap(),
                is_held: false,
                prefer_character_input: false,
            });
            cx.run_until_parked();
        };
        press(cx, "delete");
        assert_eq!(asked.try_recv().unwrap(), (3, Change::End("w1".into())));
        press(cx, "ctrl-z");
        let undo = (3, Change::CancelEnd("w1".into()));
        assert_eq!(asked.try_recv().unwrap(), undo);

        let refuse = || Update::Changed(Change::CancelEnd("w1".into()), Some("busy".into()));
        home.update(cx, |home, cx| {
            home.take(refuse(), cx);
            home.take(Update::Listed(3, Err("gone".into())), cx);
        });
        assert_eq!(refused(&home, cx), None, "one line says what is wrong");
        home.update(cx, |home, cx| {
            home.take(Update::Listed(3, Ok(sessions.clone())), cx);
            home.take(refuse(), cx);
        });
        assert_eq!(refused(&home, cx).as_deref(), Some("busy"));
        press(cx, "ctrl-z");
        assert_eq!(asked.try_recv().unwrap(), undo);
        assert_eq!(refused(&home, cx), None);

        // The service restarted: what was hidden is another session now.
        press(cx, "delete");
        assert_eq!(asked.try_recv().unwrap(), (3, Change::End("w1".into())));
        let mut others = sessions;
        others[0].created_ms = 1;
        home.update(cx, |home, cx| {
            home.take(Update::Listed(4, Ok(others)), cx);
        });
        press(cx, "ctrl-z");
        press(cx, "delete");
        assert!(asked.try_recv().is_err(), "nothing of it ends or is chosen");
        press(cx, "down");
        press(cx, "delete");
        assert_eq!(asked.try_recv().unwrap(), (4, Change::End("w1".into())));
        press(cx, "ctrl-z");
        asked.try_recv().unwrap();

        press(cx, "enter");
        assert!(watches(&home, cx));
    }

    #[gpui::test]
    fn a_tooltip_stays_inside_the_smallest_window(cx: &mut TestAppContext) {
        let (home, sessions, window) = open(cx);
        home.update(window, |home, cx| {
            home.take(Update::Listed(1, Ok(sessions)), cx);
        });
        let view = home.read_with(window, |home, cx| home.sidebar.read(cx).sessions().clone());
        // The most lines a card of many tabs could have.
        let hint = view.read_with(window, |view, _| view.hint.clone());
        let lines = "A line of the card that is wider than the window is\n".repeat(40);
        view.update(window, |view, cx| {
            view.hint = Rc::new(move |_, _, window, cx| hint(&lines, None, window, cx));
            cx.notify();
        });
        let states = [
            (150, 260., 1.),
            (90, 432., 1.),
            (90, 432., 1.25),
            (80, 260., 2.),
        ];
        for (percent, height, scale) in states {
            window.update(|_, cx| theme::set_interface_size(percent, cx));
            window.simulate_scale_factor_change(scale);
            narrow(&home, px(height), window);
            window.simulate_mouse_move(point(px(1.), px(1.)), None, Modifiers::none());
            window.run_until_parked();
            let row = window.debug_bounds("session-w1").unwrap();
            window.simulate_mouse_move(row.center(), None, Modifiers::none());
            window.executor().advance_clock(Duration::from_secs(1));
            window.run_until_parked();
            let text = window.debug_bounds("hint").unwrap();
            // The tooltip has a margin, a padding and a border around it,
            // less what rounding takes.
            let around = theme::ui(13.) * 0.875;
            let bottom = px(height) - around;
            assert!(
                text.left() > px(0.) && text.right() < px(420.) - around,
                "{text:?}"
            );
            assert!(
                text.top() >= around && text.bottom() <= bottom,
                "{percent}: {text:?}"
            );
        }
    }
    /// A page with these servers. The first lists one session, with an id that
    /// nothing else has, and the second has no `clast-browser`.
    fn open_with<'a>(
        names: [&str; 2],
        cx: &'a mut TestAppContext,
    ) -> (
        Entity<BrowserWindow>,
        tempfile::TempDir,
        mpsc::UnboundedReceiver<(Connection, Change)>,
        &'a mut VisualTestContext,
    ) {
        let (home, sessions, cx) = open(cx);
        let state = tempfile::tempdir().unwrap();
        crate::servers::change(state.path(), |kept| {
            kept.extend(names.map(Server::new));
            Ok(())
        })
        .unwrap();
        let (asks, asked) = mpsc::unbounded_channel();
        let there = SessionInfo {
            id: "there".into(),
            ..sessions[0].clone()
        };
        let mut servers = None;
        cx.update(|window, cx| {
            window.replace_root(cx, |window, cx| {
                let (endpoint, tasks, svg) = {
                    let home = home.read(cx);
                    (home.endpoint.clone(), home.tasks.clone(), home.svg.clone())
                };
                let dir = Some(state.path().to_owned());
                let list = cx.new(|cx| Servers::new(dir, tasks.clone(), Server::endpoint, cx));
                set_app_servers(list.clone(), cx);
                servers = Some(list);
                let home = cx.new(|cx| BrowserWindow::new(endpoint, tasks, svg, None, window, cx));
                Root::new(home, window, cx)
            });
        });
        let home = frame(cx);
        enter(&home, cx);
        servers.unwrap().update(cx, |servers, cx| {
            let listed = Answer::Sessions {
                list: vec![there],
                login: None,
            };
            servers.answer(0, listed, cx);
            let failed = Failure {
                short: "not installed",
                message: "It has no clast-browser.".into(),
                needs_path: true,
                sign_in: false,
            };
            servers.answer(1, Answer::Failed(failed), cx);
        });
        home.update(cx, |home, cx| {
            home.asks = asks;
            home.take(Update::Listed(1, Ok(sessions)), cx);
        });
        cx.run_until_parked();
        (home, state, asked, cx)
    }

    fn press(cx: &mut VisualTestContext, keys: &str) {
        cx.simulate_keystrokes(keys);
        cx.run_until_parked();
    }

    fn click(cx: &mut VisualTestContext, selector: &'static str) {
        let at = cx.debug_bounds(selector).expect(selector).center();
        cx.simulate_click(at, Modifiers::none());
        cx.run_until_parked();
    }

    /// A sign-in that was refused can ask the person something again.
    #[gpui::test]
    fn a_server_that_failed_is_asked_when_the_person_opens_the_list(cx: &mut TestAppContext) {
        let (home, _state, _asked, cx) = open_with(["devbox", "buildbox"], cx);
        let view = home.read_with(cx, |home, cx| home.sidebar.read(cx).servers().clone());
        let servers = view.read_with(cx, |view, _| view.servers().clone());
        let asked = |cx: &mut VisualTestContext| {
            cx.run_until_parked();
            servers.read_with(cx, |servers, _| servers.asked_at_once())
        };
        // `open_with` makes a window that nobody opened.
        assert_eq!(asked(cx), [false, false]);
        cx.simulate_resize(size(px(420.), px(260.)));
        cx.run_until_parked();
        assert_eq!(asked(cx), [false, false], "it is closed");
        for _ in 0..2 {
            click(cx, "sessions");
            assert_eq!(asked(cx), [false, true]);
            press(cx, "escape");
            assert_eq!(asked(cx), [false, false]);
        }
        press(cx, "ctrl-,");
        press(cx, "escape");
        assert_eq!(asked(cx), [false, false], "the same window goes on");

        // One that opens with the list in it, and one that is too narrow.
        for (width, asks) in [(960., true), (420., false)] {
            cx.simulate_resize(size(px(width), px(650.)));
            let home = frame(cx);
            cx.update(|window, cx| {
                let (endpoint, tasks, svg) = {
                    let home = home.read(cx);
                    (home.endpoint.clone(), home.tasks.clone(), home.svg.clone())
                };
                window.replace_root(cx, |window, cx| {
                    let home = cx.new(|cx| {
                        BrowserWindow::new(endpoint, tasks, svg, None, window, cx).opened(cx)
                    });
                    Root::new(home, window, cx)
                });
            });
            assert_eq!(asked(cx), [false, asks], "{width}");
        }
    }

    /// Without a pointer, in the smallest window at the largest usual size.
    #[gpui::test]
    fn the_keys_bring_each_session_and_server_into_view_and_act_on_it(cx: &mut TestAppContext) {
        let (home, state, mut asked, cx) = open_with(["devbox", "buildbox"], cx);
        cx.update(|_, cx| theme::set_interface_size(150, cx));
        narrow(&home, px(260.), cx);
        cx.run_until_parked();
        let stops = [
            "session-w1",
            "server-devbox",
            "session-there",
            "server-buildbox",
        ];
        let in_view = |cx: &mut VisualTestContext, stop: &'static str| {
            let at = cx.debug_bounds(stop).expect(stop);
            let page = home.read_with(cx, |home, cx| on_computer(home, cx).scroll.bounds());
            assert!(
                at.top() >= page.top() && at.bottom() <= page.bottom(),
                "{stop}: {at:?} in {page:?}"
            );
            assert!(page.bottom() <= px(260.));
        };
        for stop in stops.into_iter().chain([stops[0]]) {
            press(cx, "down");
            in_view(cx, stop);
        }
        for stop in stops.into_iter().rev() {
            press(cx, "up");
            in_view(cx, stop);
        }

        let kept = |at: usize| crate::servers::load(state.path()).unwrap().remove(at);
        press(cx, "down");
        press(cx, "enter");
        assert!(!kept(0).open && cx.debug_bounds("session-there").is_none());
        press(cx, "down");
        in_view(cx, "server-buildbox");
        press(cx, "p");
        cx.simulate_input("r /x");
        press(cx, "enter");
        assert_eq!(kept(1).browser.as_deref(), Some("r /x"));
        // The keys go on at the same server, which connects again now.
        press(cx, "delete");
        assert_eq!(crate::servers::load(state.path()).unwrap().len(), 1);
        press(cx, "space");
        assert!(kept(0).open);
        press(cx, "down");
        press(cx, "enter");
        let watched = home.read_with(cx, |home, _| home.agent().cloned());
        let watched = watched.expect("the server's tab");
        assert!(watched.read_with(cx, |view, _| view.link.server.is_some()));
        assert!(asked.try_recv().is_err(), "nothing for this computer");
    }

    #[gpui::test]
    fn the_form_has_the_keys_until_it_closes(cx: &mut TestAppContext) {
        let (home, state, mut asked, cx) = open_with(["devbox", "buildbox"], cx);
        press(cx, "down");
        narrow(&home, px(260.), cx);
        press(cx, "ctrl-n");
        let field = cx.debug_bounds("server-form").expect("the form");
        assert!(
            field.top() >= px(44.) && field.top() < px(200.),
            "{field:?}"
        );
        cx.simulate_input("p r z");
        press(cx, "delete tab enter");
        let kept = || crate::servers::load(state.path()).unwrap();
        assert_eq!(kept().len(), 2, "that is no name");
        assert!(asked.try_recv().is_err());
        press(cx, "escape");
        assert!(cx.debug_bounds("server-form").is_none());
        press(cx, "delete");
        assert_eq!(asked.try_recv().unwrap().1, Change::End("w1".into()));

        click(cx, "add-server");
        cx.simulate_input("shop");
        press(cx, "enter");
        assert_eq!(kept().len(), 3);
        let row = cx.debug_bounds("server-shop").unwrap();
        assert!(row.bottom() <= px(260.), "{row:?}");
        let chosen = home.read_with(cx, |home, cx| home.sidebar.read(cx).selected(cx));
        assert!(matches!(chosen, Some(Selected::There(at)) if at.session.is_none()));
        let here = home.read_with(cx, |home, cx| on_computer(home, cx).selected.clone());
        assert_eq!(here, None, "one thing alone is marked");
        press(cx, "delete");
        assert_eq!(kept().len(), 2, "the keys are at the new one");
    }

    /// Neither this computer's service nor a server takes the other along.
    #[gpui::test]
    fn what_fails_here_and_there_is_said_apart(cx: &mut TestAppContext) {
        let (home, state, _asked, cx) = open_with(["devbox", "buildbox"], cx);
        home.update(cx, |home, cx| {
            let refuse = Update::Changed(Change::End("w1".into()), Some("busy".into()));
            home.take(refuse, cx);
        });
        // In the way of the file that is written first.
        let new = state.path().join("shell-servers.json.new");
        std::fs::create_dir(&new).unwrap();
        click(cx, "server-devbox");
        assert!(cx.debug_bounds("server-refused").is_some());
        assert_eq!(refused(&home, cx).as_deref(), Some("busy"));
        std::fs::remove_dir(&new).unwrap();
        click(cx, "server-devbox");
        assert!(cx.debug_bounds("server-refused").is_none());
        assert!(refused(&home, cx).is_some());

        home.update(cx, |home, cx| {
            home.take(Update::Listed(1, Err(NOT_RUNNING.into())), cx);
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("no-sessions-here").is_some());
        assert!(cx.debug_bounds("session-w1").is_none());
        click(cx, "open-there");
        assert!(watches(&home, cx));
    }

    #[gpui::test]
    fn undo_takes_back_what_was_ended_last_on_any_computer(cx: &mut TestAppContext) {
        let (home, _state, mut asked, cx) = open_with(["devbox", "buildbox"], cx);
        narrow(&home, px(260.), cx);
        press(cx, "down");
        press(cx, "delete");
        assert_eq!(asked.try_recv().unwrap().1, Change::End("w1".into()));
        std::thread::sleep(Duration::from_millis(5));
        press(cx, "down down");
        press(cx, "delete");
        assert!(asked.try_recv().is_err());
        // Both lines stay in view, whatever the page scrolls.
        let undo = cx.debug_bounds("undo-end").unwrap();
        assert!(undo.bottom() < px(130.), "{undo:?}");
        let left = |cx: &mut VisualTestContext| {
            home.read_with(cx, |home, cx| {
                let there = on_servers(home, cx).views(cx).next().unwrap().0.read(cx);
                (
                    on_computer(home, cx).undo_until().is_some(),
                    there.undo_until().is_some(),
                )
            })
        };
        assert_eq!(left(cx), (true, true));
        press(cx, "ctrl-z");
        assert_eq!(left(cx), (true, false));
        assert!(asked.try_recv().is_err());
        press(cx, "ctrl-z");
        assert_eq!(asked.try_recv().unwrap().1, Change::CancelEnd("w1".into()));
    }

    /// Has the first of the page's servers list `sessions`.
    fn answer(
        home: &Entity<BrowserWindow>,
        sessions: Vec<SessionInfo>,
        cx: &mut VisualTestContext,
    ) {
        let servers = home.read_with(cx, |home, cx| on_servers(home, cx).servers().clone());
        servers.update(cx, |servers, cx| {
            let listed = Answer::Sessions {
                list: sessions,
                login: None,
            };
            servers.answer(0, listed, cx);
        });
        cx.run_until_parked();
    }

    fn session(id: &str, state: &str, space: Option<&str>) -> SessionInfo {
        serde_json::from_value(serde_json::json!({
            "id": id, "created_ms": 0, "agents": 1, "tabs": 1, "provenance": "explicit",
            "state": state, "engine": "chromium", "mode": "headless", "open_tabs": ["t1"],
            "space": space,
        }))
        .unwrap()
    }

    /// Their buttons are the same but for the computer.
    #[gpui::test]
    fn each_undo_and_each_question_is_about_its_own_computer(cx: &mut TestAppContext) {
        let (home, _state, mut asked, cx) = open_with(["devbox", "buildbox"], cx);
        let ended = |cx: &mut VisualTestContext| {
            home.read_with(cx, |home, cx| {
                let there = on_servers(home, cx).views(cx).next().unwrap().0.read(cx);
                [on_computer(home, cx), there].map(|view| view.undo_until().is_some())
            })
        };
        press(cx, "down");
        press(cx, "delete");
        asked.try_recv().unwrap();
        press(cx, "down down");
        press(cx, "delete");
        assert_eq!(ended(cx), [true, true]);
        // This computer's line is the one above.
        let there = cx.debug_bounds("undo-end").unwrap().center();
        let here = there - point(px(0.), theme::ui(28.));
        cx.simulate_click(here, Modifiers::none());
        cx.run_until_parked();
        assert_eq!(ended(cx), [false, true]);
        assert_eq!(asked.try_recv().unwrap().1, Change::CancelEnd("w1".into()));
        click(cx, "undo-end");
        assert_eq!(ended(cx), [false, false]);
        assert!(asked.try_recv().is_err());

        let space = |id| session(id, "active", Some("/src/shop"));
        home.update(cx, |home, cx| {
            home.take(Update::Listed(1, Ok(vec![space("w1")])), cx);
        });
        answer(&home, vec![space("there")], cx);
        press(cx, "down down");
        press(cx, "delete");
        press(cx, "down down");
        press(cx, "delete");
        let asks = |cx: &mut VisualTestContext| {
            home.read_with(cx, |home, cx| {
                let there = on_servers(home, cx).views(cx).next().unwrap().0.read(cx);
                [on_computer(home, cx), there].map(|view| view.deleting().is_some())
            })
        };
        assert_eq!(asks(cx), [true, true]);
        click(cx, "confirm-delete-space");
        assert_eq!(asks(cx), [true, false]);
        assert!(asked.try_recv().is_err(), "nothing for this computer");
        click(cx, "confirm-delete-space");
        let delete = Change::DeleteSpace("w1".into());
        assert_eq!(asked.try_recv().unwrap().1, delete);
    }

    #[gpui::test]
    fn the_keys_leave_a_session_alone_that_is_folded_away(cx: &mut TestAppContext) {
        let (home, state, _asked, cx) = open_with(["devbox", "buildbox"], cx);
        press(cx, "down down down");
        click(cx, "server-devbox");
        press(cx, "delete");
        press(cx, "enter");
        let ends = |cx: &mut VisualTestContext| {
            home.read_with(cx, |home, cx| {
                let there = on_servers(home, cx).views(cx).next().unwrap().0.read(cx);
                there.undo_until().is_some()
            })
        };
        assert!(!ends(cx));
        let kept = crate::servers::load(state.path()).unwrap();
        assert!(kept.len() == 2 && !kept[0].open);
        click(cx, "server-devbox");
        press(cx, "delete");
        assert!(ends(cx), "it is marked still");
    }

    /// The page was left meanwhile, so only the lists say what ends.
    #[gpui::test]
    fn undo_never_picks_one_of_several(cx: &mut TestAppContext) {
        let (home, _state, mut asked, cx) = open_with(["devbox", "buildbox"], cx);
        let sessions = [("w1", "active"), ("w2", "ending")];
        let sessions = sessions.map(|(id, state)| session(id, state, None));
        home.update(cx, |home, cx| {
            home.take(Update::Listed(1, Ok(sessions.to_vec())), cx);
            let chosen = SessionKey {
                id: "w1".into(),
                created_ms: 0,
            };
            let chosen = Some(Selected::Here(chosen));
            home.sidebar.update(cx, |view, cx| view.choose(chosen, cx));
        });
        answer(&home, vec![session("there", "ending", None)], cx);
        press(cx, "ctrl-z");
        assert!(asked.try_recv().is_err());
        answer(&home, vec![session("there", "active", None)], cx);
        press(cx, "ctrl-z");
        assert_eq!(asked.try_recv().unwrap().1, Change::CancelEnd("w2".into()));

        // Nor one that does not show.
        home.update(cx, |home, cx| {
            let still = vec![session("w1", "active", None)];
            home.take(Update::Listed(1, Ok(still)), cx);
        });
        answer(&home, vec![session("there", "ending", None)], cx);
        let there = home.read_with(cx, |home, cx| {
            on_servers(home, cx).views(cx).next().unwrap().0.clone()
        });
        click(cx, "server-devbox");
        press(cx, "ctrl-z");
        click(cx, "server-devbox");
        // It gives nothing while the service is at it.
        let undone = there.update(cx, |view, cx| view.undo(cx));
        assert_eq!(undone, Some(Change::CancelEnd("there".into())));
    }

    #[gpui::test]
    fn a_press_on_one_question_never_answers_the_next(cx: &mut TestAppContext) {
        let (home, _state, mut asked, cx) = open_with(["devbox", "buildbox"], cx);
        let spaces = ["w1", "w2"].map(|id| session(id, "active", Some("/src/shop")));
        home.update(cx, |home, cx| {
            home.take(Update::Listed(1, Ok(spaces.to_vec())), cx);
        });
        press(cx, "down");
        press(cx, "delete");
        let asks = |cx: &mut VisualTestContext| {
            home.read_with(cx, |home, cx| {
                on_computer(home, cx).deleting().map(str::to_owned)
            })
        };
        let first = asks(cx).unwrap();
        let at = cx.debug_bounds("confirm-delete-space").unwrap().center();
        cx.simulate_mouse_down(at, MouseButton::Left, Modifiers::none());
        press(cx, "down");
        press(cx, "delete");
        let second = asks(cx).unwrap();
        assert_ne!(first, second);
        cx.simulate_mouse_up(at, MouseButton::Left, Modifiers::none());
        cx.run_until_parked();
        assert!(asked.try_recv().is_err());
        assert_eq!(asks(cx), Some(second));
    }

    #[gpui::test]
    fn the_form_for_a_path_never_keeps_the_keys_out_of_sight(cx: &mut TestAppContext) {
        let (home, state, _asked, cx) = open_with(["buildbox", "devbox"], cx);
        press(cx, "up");
        press(cx, "p");
        cx.simulate_input("/opt");
        let servers = home.read_with(cx, |home, cx| on_servers(home, cx).servers().clone());
        servers.update(cx, |servers, cx| {
            let listed = Answer::Sessions {
                list: vec![session("back", "active", None)],
                login: None,
            };
            servers.answer(1, listed, cx);
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("session-back").is_some());
        assert!(cx.debug_bounds("server-form").is_some());
        cx.simulate_input("/x");
        press(cx, "enter");
        let kept = || crate::servers::load(state.path()).unwrap();
        assert_eq!(kept()[1].browser.as_deref(), Some("/opt/x"));

        let fail = |cx: &mut VisualTestContext| {
            servers.update(cx, |servers, cx| {
                let failed = Failure {
                    short: "not installed",
                    message: "It has no clast-browser.".into(),
                    needs_path: true,
                    sign_in: false,
                };
                servers.answer(1, Answer::Failed(failed), cx);
            });
            cx.run_until_parked();
        };
        fail(cx);
        let form = |cx: &mut VisualTestContext| cx.debug_bounds("server-form").is_some();
        let elsewhere = |cx: &mut VisualTestContext| {
            let bottom = home.read_with(cx, |home, cx| {
                on_computer(home, cx).scroll.bounds().bottom()
            });
            cx.simulate_click(point(px(20.), bottom - px(4.)), Modifiers::none());
            cx.run_until_parked();
        };
        press(cx, "p");
        cx.simulate_input("/new");
        elsewhere(cx);
        press(cx, "p");
        cx.simulate_input("er");
        let text = home.read_with(cx, |home, cx| on_servers(home, cx).typed(cx));
        assert_eq!(text.as_deref(), Some("/opt/x/newer"));
        elsewhere(cx);
        press(cx, "escape");
        assert!(!form(cx));
        press(cx, "p");
        cx.simulate_input("/y");
        press(cx, "enter");
        assert_eq!(kept()[1].browser.as_deref(), Some("/opt/x/y"));
        fail(cx);
        press(cx, "p");
        assert!(form(cx));
        click(cx, "server-devbox");
        assert!(!form(cx));
        press(cx, "space");
        assert!(kept()[1].open, "the page has the keys again");
    }

    /// What is above it answers last.
    #[gpui::test]
    fn what_the_keys_chose_on_a_server_stays_in_view(cx: &mut TestAppContext) {
        let (home, _state, _asked, cx) = open_with(["devbox", "buildbox"], cx);
        narrow(&home, px(260.), cx);
        let in_view = |cx: &mut VisualTestContext, row: &'static str| {
            let at = cx.debug_bounds(row).unwrap();
            let page = home.read_with(cx, |home, cx| on_computer(home, cx).scroll.bounds());
            assert!(
                at.top() >= page.top() && at.bottom() <= page.bottom(),
                "{row}: {at:?} in {page:?}"
            );
        };
        let list = |cx: &mut VisualTestContext, listing| {
            home.update(cx, |home, cx| home.take(Update::Listed(2, listing), cx));
            cx.run_until_parked();
        };
        let many = || (0..20).map(|n| session(&format!("w{n}"), "active", None));
        press(cx, "down down down");
        list(cx, Err(NOT_RUNNING.into()));
        in_view(cx, "session-there");
        list(cx, Ok(many().collect()));
        in_view(cx, "session-there");
        // As many rows, and each is higher.
        let taller = || {
            many().map(|session| SessionInfo {
                open_tabs: ["t1", "t2", "t3"].map(str::to_owned).to_vec(),
                ..session
            })
        };
        list(cx, Ok(taller().collect()));
        in_view(cx, "session-there");

        // The person looks at something else.
        let offset = |cx: &mut VisualTestContext| {
            home.read_with(cx, |home, cx| on_computer(home, cx).scroll.offset())
        };
        home.update(cx, |home, cx| {
            let to = point(px(0.), px(-100.));
            on_computer(home, cx).scroll.set_offset(to);
            cx.notify();
        });
        cx.run_until_parked();
        list(cx, Ok(many().collect()));
        assert_eq!(offset(cx).y, px(-100.));

        press(cx, "down");
        in_view(cx, "server-buildbox");
        answer(&home, many().collect(), cx);
        in_view(cx, "server-buildbox");
        answer(&home, Vec::new(), cx);
        in_view(cx, "server-buildbox");
        press(cx, "p");
        answer(&home, many().collect(), cx);
        in_view(cx, "server-form");
        press(cx, "escape");

        // The form for a new server is far above the marked session.
        press(cx, "up");
        press(cx, "ctrl-n");
        in_view(cx, "server-form");
        list(cx, Ok(taller().collect()));
        in_view(cx, "server-form");
        press(cx, "escape");
        in_view(cx, "session-w19");
    }

    /// The next question or Undo comes to where the pointer is.
    #[gpui::test]
    fn a_double_click_answers_for_one_computer_alone(cx: &mut TestAppContext) {
        let (home, _state, mut asked, cx) = open_with(["devbox", "buildbox"], cx);
        let space = |id| session(id, "active", Some("/src/shop"));
        home.update(cx, |home, cx| {
            home.take(Update::Listed(1, Ok(vec![space("w1")])), cx);
        });
        answer(&home, vec![space("there")], cx);
        press(cx, "down");
        press(cx, "delete");
        press(cx, "down down");
        press(cx, "delete");
        let second = |cx: &mut VisualTestContext, on: &'static str| {
            let position = cx.debug_bounds(on).unwrap().center();
            cx.simulate_event(gpui::MouseDownEvent {
                position,
                click_count: 2,
                ..Default::default()
            });
            cx.simulate_event(gpui::MouseUpEvent {
                position,
                click_count: 2,
                ..Default::default()
            });
            cx.run_until_parked();
        };
        let there = |cx: &mut VisualTestContext| {
            home.read_with(cx, |home, cx| {
                on_servers(home, cx).views(cx).next().unwrap().0.clone()
            })
        };
        click(cx, "confirm-delete-space");
        second(cx, "confirm-delete-space");
        let asks = home.read_with(cx, |home, cx| on_computer(home, cx).deleting().is_some());
        assert!(asks && asked.try_recv().is_err());
        second(cx, "undo-end");
        let there = there(cx);
        assert!(there.read_with(cx, |view, _| view.undo_until().is_some()));
    }
}
