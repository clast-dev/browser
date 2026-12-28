//! The servers under the sidebar's Browser sessions (#893): the shared view,
//! and what it needs from the window.
//!
//! For a server the app only looks and helps. It hosts no workspace and no
//! profile there, and offers it no login, note, file or recording.

use std::rc::Rc;

use gpui::{App, Context, Entity, FocusHandle, Subscription, Window, prelude::*};

use super::control::OnScreen;
use super::sidebar_hint::{self, Place};
use super::{Installed, Shell};
use crate::ui::servers::{AskedOn, ServersEvent, ServersView, app_servers};
use crate::ui::sessions::SECTION_HEIGHT;

/// The tab on screen, and whether the person drives an agent's there. `None`
/// while the window starts, before its own tabs are there.
type Seen = Option<(Option<OnScreen>, bool)>;

pub(super) struct ServersUi {
    pub(super) view: Entity<ServersView>,
    /// The alert the person opened, until its server says where that is, and
    /// what they saw then.
    pub(super) reveal: Option<(String, Seen)>,
    _events: [Subscription; 2],
}

impl ServersUi {
    /// `None` in a test's window, which has no runtime to connect on.
    pub(super) fn new(
        dir: Option<std::path::PathBuf>,
        window: &mut Window,
        cx: &mut Context<Shell>,
    ) -> Option<Self> {
        let tasks = cx.try_global::<Installed>()?.0.clone();
        let servers = app_servers(dir, tasks, cx);
        Some(Self::on(servers, window, cx))
    }

    fn on(
        servers: Entity<crate::ui::servers::Servers>,
        window: &mut Window,
        cx: &mut Context<Shell>,
    ) -> Self {
        let hint = Rc::new(
            |text: &str,
             face: crate::ui::sessions::Face,
             window: &mut Window,
             cx: &mut gpui::App| {
                sidebar_hint::build(text, face, Place::Pointer, window, cx)
            },
        );
        let answers = cx.observe(&servers, |shell, _, cx| shell.try_reveal_on_server(cx));
        let view = cx.new(|cx| ServersView::new(servers, hint, cx));
        let events = cx.subscribe_in(&view, window, |shell, _, event, window, cx| match event {
            ServersEvent::Watch(tab) => {
                // It would cover the page.
                shell.leave_history(window, cx);
                shell.watch_server_tab(tab, cx);
            }
            ServersEvent::Removed(server) => {
                let on = |on: &super::watch::OnServer| on.id == *server;
                if shell.watched_server().is_some_and(on) {
                    shell.stop_watching(cx);
                }
            }
            ServersEvent::Failed(why) => {
                shell.watch_error = Some((None, why.clone()));
                shell.error = Some(why.clone());
                cx.notify();
            }
            ServersEvent::TryAgain(server) => {
                shell.forget_watch_error(Some(*server));
                cx.notify();
            }
            ServersEvent::Opened(form) => shell.form_keys.form = Some(form.clone()),
            ServersEvent::Closed => shell.give_keys_back(window, cx),
        });
        Self {
            view,
            reveal: None,
            _events: [events, answers],
        }
    }
}

/// What the person types into.
enum Keys {
    Page(OnScreen),
    Field(FocusHandle),
}

/// Who had the keys before the form for a server.
#[derive(Default)]
pub(super) struct FormKeys {
    /// Before the last press or key that did not find them in the form. A
    /// press takes them for the window, and only then opens or closes it.
    before: Option<Keys>,
    /// The form, while it is open.
    form: Option<FocusHandle>,
}

impl Shell {
    /// Asks each server that failed now, if the list shows.
    pub(super) fn try_failed_servers(&self, cx: &App) {
        if let Some(servers) = &self.servers
            && !self.sidebar_collapsed
            && !self.settings_open()
        {
            servers.view.read(cx).servers().read(cx).try_failed();
        }
    }

    /// Shows what the request with this [`alerts::Alert::id`] is about, once
    /// its server answered: right after the app starts none has.
    ///
    /// [`alerts::Alert::id`]: crate::alerts::Alert::id
    pub(super) fn reveal_server_request(&mut self, alert: String, cx: &mut Context<Self>) {
        // The last alert the person opened counts.
        self.reveal = None;
        let seen = self.seen();
        if let Some(servers) = &mut self.servers {
            servers.reveal = Some((alert, seen));
            self.try_reveal_on_server(cx);
        }
    }

    fn seen(&self) -> Seen {
        let tab = self.on_screen();
        let starts = tab.is_none() && !self.connected;
        (!starts).then(|| (tab, self.driving()))
    }

    /// The window has its own tabs: what the person does from here on ends the
    /// wait of an alert they opened before.
    pub(super) fn started(&mut self) {
        let seen = self.seen();
        let reveal = self.servers.as_mut().and_then(|ui| ui.reveal.as_mut());
        if let Some((_, then @ None)) = reveal {
            *then = seen;
        }
    }

    fn try_reveal_on_server(&mut self, cx: &mut Context<Self>) {
        let now = self.seen();
        let Some(ui) = &mut self.servers else {
            return;
        };
        let Some((alert, then)) = ui.reveal.take() else {
            return;
        };
        // The person chose another tab since, or took control of this one.
        if then.is_some() && then != now {
            return;
        }
        let servers = ui.view.read(cx).servers().clone();
        let Some(asked) = servers.read(cx).asked(&alert) else {
            return;
        };
        if matches!(asked, AskedOn::Unknown(_)) {
            ui.reveal = Some((alert, now));
            return;
        }
        self.settings = None;
        self.history = None;
        match asked {
            AskedOn::Tab(tab) => self.watch_server_tab(&tab, cx),
            AskedOn::Row(chosen) | AskedOn::Unknown(chosen) => {
                if self.sidebar_collapsed {
                    self.toggle_sidebar(cx);
                }
                servers.update(cx, |servers, cx| servers.unfold(chosen.server, cx));
            }
        }
        cx.notify();
    }

    fn keys(&self, window: &Window, cx: &App) -> Option<Keys> {
        let focused = window.focused(cx);
        let drawn = focused.as_ref() == Some(&self.page_keys.read(cx).focus);
        if self.page_should_have_focus || self.native_page_has_keys || drawn {
            return self.on_screen().map(Keys::Page);
        }
        let form = self.form_keys.form.as_ref();
        let in_form = |focused: &FocusHandle| form.is_some_and(|f| f.contains(focused, window));
        let field = focused.filter(|focused| *focused != self.focus && !in_form(focused));
        field.map(Keys::Field)
    }

    /// Call it before a press or a key does anything in the window.
    pub(super) fn remember_keys(&mut self, window: &Window, cx: &App) {
        let keys = self.keys(window, cx);
        if keys.is_some() || self.form_keys.form.is_none() {
            self.form_keys.before = keys;
        }
    }

    fn give_keys_back(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // The person went on to something else while the form was open.
        let elsewhere = self.keys(window, cx).is_some();
        let before = std::mem::take(&mut self.form_keys).before;
        if elsewhere {
            return;
        }
        self.take_keys(window, cx);
        match before {
            Some(Keys::Field(field)) if self.focus.contains(&field, window) => {
                field.focus(window, cx);
            }
            Some(Keys::Page(page)) if self.on_screen().as_ref() == Some(&page) => {
                self.focus_shown_page(window, cx);
            }
            // It does not show any more. What shows now may be a tab that an
            // agent brought up, so nothing has them until the person says so.
            _ => {}
        }
    }

    /// Gives the keys to the page on screen, if they can go there.
    fn focus_shown_page(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings_open() || self.history_open() || self.viewer.is_some() {
            return;
        }
        if self.personal_tab().is_some() || self.watched().is_none() {
            self.focus_page(window, cx);
        } else if !self.driving() {
            // The agent has it.
        } else if let Some(page) = self.guest.page() {
            if let Some(native) = page.window() {
                native.makeFirstResponder(Some(&page));
            }
        } else {
            let focus = self.page_keys.read(cx).focus.clone();
            focus.focus(window, cx);
            self.watch_view.focus_page();
        }
    }

    pub(super) fn add_server(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(servers) = &self.servers {
            let view = servers.view.clone();
            view.update(cx, |view, cx| view.open_form(window, cx));
        }
    }

    /// The servers, under the window's own sessions.
    pub(super) fn servers_section(&self, cx: &mut Context<Self>) -> Option<Entity<ServersView>> {
        let view = &self.servers.as_ref()?.view;
        if view.read(cx).is_empty(cx) {
            return None;
        }
        let watched = self.watching.as_ref().and_then(|watch| {
            let server = watch.server.as_ref()?;
            Some((server.id, watch.session.clone(), watch.tab.clone()))
        });
        // Room for two servers.
        let max_height = self.section_height(1.5 * SECTION_HEIGHT);
        let place = Place::Sidebar(self.sidebar_width());
        view.update(cx, |view, _| {
            view.watched = watched;
            view.max_height = max_height;
            view.hint = Rc::new(move |text, face, window, cx| {
                sidebar_hint::build(text, face, place, window, cx)
            });
        });
        Some(view.clone())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::path::Path;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use clast_browser_engine_fake::{DrivingEngine, KeyLog};
    use clast_browser_sdk::{
        BridgeOptions, Client, DriveInput, Endpoint, ErrorCode, HumanReason, RemoteEndpoint,
        SessionState, Tab,
    };
    use gpui::TestAppContext;
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
    use tokio::sync::{Notify, mpsc, oneshot, watch};

    use super::super::watch::{DriveCommand, WatchStart, WatchUpdate};
    use super::super::{Command, Update, start_test_service_with};
    use super::*;
    use crate::alerts;
    use crate::servers::{Answer, Asked, Server, change_sessions, follow};
    use crate::sessions::{Change, SessionKey};
    use crate::ui::servers::Servers;

    /// A machine with a service of its own and an agent with a tab.
    struct Machine {
        dir: tempfile::TempDir,
        runtime: tokio::runtime::Runtime,
        agent: Client,
        session: String,
        tab: Tab,
        /// What came over "SSH", by the name of the operation.
        asked: Arc<Mutex<BTreeSet<String>>>,
    }

    impl Machine {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let engine = DrivingEngine(KeyLog::default());
            let (runtime, _, endpoint) = start_test_service_with(dir.path(), engine);
            let asked = Arc::<Mutex<BTreeSet<String>>>::default();
            let (agent, session, tab) = runtime.block_on(async {
                let near = tokio::net::UnixListener::bind(dir.path().join("ssh")).unwrap();
                tokio::spawn(sshd(near, endpoint.clone(), asked.clone()));
                let mut owner = endpoint.journal().await.unwrap();
                let grant = owner.create_workspace().await.unwrap();
                let mut agent = Client::connect(&endpoint.socket, &grant.token)
                    .await
                    .unwrap();
                let tab = agent.open_tab(Some("http://fixture.test/a")).await.unwrap();
                (agent, grant.workspace, tab)
            });
            Self {
                dir,
                runtime,
                agent,
                session,
                tab,
                asked,
            }
        }

        fn name(&self) -> String {
            self.dir.path().join("ssh").display().to_string()
        }

        fn held_by_the_person(&mut self) -> bool {
            match self.runtime.block_on(self.agent.reload(&self.tab)) {
                Ok(()) => false,
                Err(error) if error.code() == Some(ErrorCode::UnderHumanControl) => true,
                Err(error) => panic!("{error}"),
            }
        }
    }

    /// Runs the bridge for each connection, as `ssh` does on the server.
    async fn sshd(
        near: tokio::net::UnixListener,
        endpoint: Endpoint,
        asked: Arc<Mutex<BTreeSet<String>>>,
    ) {
        loop {
            let (stream, _) = near.accept().await.unwrap();
            let (endpoint, asked) = (endpoint.clone(), asked.clone());
            tokio::spawn(async move {
                let (read, write) = stream.into_split();
                let (mut on, input) = tokio::io::duplex(1 << 16);
                tokio::spawn(async move {
                    let mut lines = BufReader::new(read).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let said: serde_json::Value = serde_json::from_str(&line).unwrap();
                        if let Some(op) = said["op"]["op"].as_str() {
                            asked.lock().unwrap().insert(op.to_owned());
                        }
                        if on.write_all(format!("{line}\n").as_bytes()).await.is_err() {
                            return;
                        }
                    }
                });
                let options = BridgeOptions {
                    silence_limit: None,
                    newest_picture: true,
                };
                let _ = endpoint.bridge(input, write, options).await;
            });
        }
    }

    /// `ssh` to a [`Machine`], whose name is its socket. A file beside it
    /// has the login that is set up.
    fn ssh(server: &Server) -> Result<RemoteEndpoint, String> {
        let connects = r#"
            [ "$1" = -G ] && exec cat "$3.login"
            while [ "$1" != -- ]; do shift; done
            exec /usr/bin/nc -U "$2""#;
        Ok(server
            .endpoint()?
            .with_ssh("/bin/sh", ["-c", connects, "ssh"]))
    }

    /// The window's scheduler wants every wake on its own thread, so the
    /// window's side of the connections runs only in here.
    fn until(
        runtime: &tokio::runtime::Runtime,
        cx: &mut TestAppContext,
        what: &str,
        mut done: impl FnMut(&mut TestAppContext) -> bool,
    ) {
        let started = Instant::now();
        loop {
            cx.run_until_parked();
            if done(cx) {
                return;
            }
            assert!(started.elapsed() < Duration::from_secs(20), "{what}");
            runtime.block_on(async { tokio::time::sleep(Duration::from_millis(20)).await });
        }
    }

    /// The sessions here and the servers give way to the tabs and Settings, but
    /// only as far as the window is low.
    #[gpui::test]
    fn the_sidebar_shows_tabs_and_settings_above_and_below_the_servers(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        cx.update(crate::ui::init);
        let mut runtime = tokio::runtime::Builder::new_current_thread();
        let runtime = runtime.enable_all().build().unwrap();
        let here = tempfile::tempdir().unwrap();
        crate::servers::change(here.path(), |servers| {
            servers.extend(["/nowhere/one", "/nowhere/two"].map(Server::new));
            Ok(())
        })
        .unwrap();
        let (dir, tasks) = (Some(here.path().to_owned()), runtime.handle().clone());
        let servers = cx.new(|cx| Servers::new(dir, tasks, ssh, cx));
        let (actions, _commands) = mpsc::channel(8);
        let (shell, cx) = cx.add_window_view(|window, cx| {
            let (_, updates) = mpsc::channel(1);
            let mut shell = Shell::new(window, cx, actions, updates, None);
            shell.connected = true;
            shell.sessions.open = true;
            shell.servers = Some(ServersUi::on(servers, window, cx));
            shell
        });
        let mut frame = crate::Frame::default();
        for tab in ["a", "b", "c"] {
            frame.opened(Tab(tab.into()));
        }
        let session = |id: usize| {
            serde_json::from_value(serde_json::json!({
                "id": format!("w{id}"), "created_ms": 0, "agents": 0, "tabs": 1,
                "provenance": "explicit", "state": "active",
            }))
            .unwrap()
        };
        cx.update(|window, cx| {
            shell.update(cx, |shell, cx| {
                shell.update(Update::Changed(frame), window, cx);
                let sessions = (1..=6).map(session).collect();
                shell.update(Update::Sessions(Some(sessions)), window, cx);
            });
        });
        until(&runtime, cx, "the servers cannot be reached", |cx| {
            cx.read(|cx| {
                let servers = shell.read(cx).servers.as_ref().unwrap();
                servers.view.read(cx).failed(cx) == 2
            })
        });
        for (height, whole) in [(560., false), (1000., true)] {
            cx.simulate_resize(gpui::size(gpui::px(900.), gpui::px(height)));
            cx.run_until_parked();
            let mut bounds = |name| cx.debug_bounds(name).expect(name);
            let servers = bounds("servers");
            let settings = bounds("settings-entry");
            assert!(settings.bottom() <= gpui::px(height), "{settings:?}");
            assert!(servers.bottom() <= settings.top(), "{servers:?}");
            assert!(bounds("tab-c").bottom() <= bounds("sessions-section").top());
            // The last one's.
            let failure = bounds("server-failure");
            assert_eq!(failure.bottom() <= servers.bottom(), whole, "{failure:?}");
        }
        // With no room for the tabs either, Settings and the headers stay.
        cx.simulate_resize(gpui::size(gpui::px(900.), gpui::px(230.)));
        cx.run_until_parked();
        let settings = cx.debug_bounds("settings-entry").unwrap();
        let sessions = cx.debug_bounds("sessions-section").unwrap();
        assert!(settings.bottom() <= gpui::px(230.), "{settings:?}");
        assert!(sessions.size.height >= gpui::px(28.), "{sessions:?}");
        // So do Undo and the form that the person has open.
        cx.simulate_resize(gpui::size(gpui::px(900.), gpui::px(330.)));
        cx.update(|window, cx| {
            shell.update(cx, |shell, cx| {
                shell.end_session("w1".into(), cx);
                shell.add_server(window, cx);
            });
        });
        cx.run_until_parked();
        let mut bounds = |name| cx.debug_bounds(name).expect(name);
        let (sessions, servers) = (bounds("sessions-section"), bounds("servers"));
        assert!(bounds("undo-end").bottom() <= sessions.bottom());
        assert!(servers.size.height >= gpui::px(60.), "{servers:?}");
        assert!(bounds("settings-entry").bottom() <= gpui::px(330.));
        cx.simulate_keystrokes("escape");
        cx.simulate_resize(gpui::size(gpui::px(900.), gpui::px(1000.)));
        cx.run_until_parked();

        // Try again ends what was said about a tab on that server, and nothing
        // that was said since or about another.
        let servers = shell.read_with(cx, |shell, _| shell.servers.as_ref().unwrap().view.clone());
        let [first, last] = servers.read_with(cx, |servers, _| [0, 1].map(|at| servers.id(at)));
        let lost = |shell: &mut Shell| {
            shell.watch_error = Some((Some(last), "lost".into()));
            shell.error = Some("lost".into());
        };
        shell.update(cx, |shell, _| {
            lost(shell);
            shell.forget_watch_error(Some(first));
            shell.forget_watch_error(None);
            assert_eq!(shell.error.as_deref(), Some("lost"));
            shell.error = Some("no workspace".into());
            shell.forget_watch_error(Some(last));
            assert_eq!(shell.error.as_deref(), Some("no workspace"));
            lost(shell);
        });
        let again = cx.debug_bounds("try-server").unwrap().center();
        cx.simulate_click(again, gpui::Modifiers::none());
        assert_eq!(shell.read_with(cx, |shell, _| shell.error.clone()), None);
    }

    /// The agents on two servers ask with the same ids. An alert can be
    /// opened before its server answered: the app has just started.
    #[gpui::test]
    fn an_alert_opens_the_tab_on_its_own_server(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        cx.update(crate::ui::init);
        let here = tempfile::tempdir().unwrap();
        let mut runtime = tokio::runtime::Builder::new_current_thread();
        let runtime = runtime.enable_all().build().unwrap();
        let mut machines = [Machine::new(), Machine::new()];
        let ids = machines.each_mut().map(|machine| {
            let name = machine.name();
            machine.runtime.block_on(async {
                let asked = machine
                    .agent
                    .request_human(&machine.tab, HumanReason::Login, None);
                asked.await.unwrap();
                let there = ssh(&Server::new(&name)).unwrap();
                let listed = there.list_sessions().await.unwrap();
                let alert = alerts::requests(Some(&name), &listed).next();
                alert.unwrap().id()
            })
        });
        crate::servers::change(here.path(), |servers| {
            servers.extend(machines.each_ref().map(|m| Server::new(&m.name())));
            // A folded one alerts like any other.
            servers[1].open = false;
            Ok(())
        })
        .unwrap();
        let (dir, tasks) = (Some(here.path().to_owned()), runtime.handle().clone());
        let servers = cx.new(|cx| Servers::new(dir, tasks, ssh, cx));
        let (actions, _commands) = mpsc::channel(32);
        let window = cx.add_window(|window, cx| {
            let (_, updates) = mpsc::channel(1);
            let mut shell = Shell::new(window, cx, actions, updates, None);
            shell.servers = Some(ServersUi::on(servers.clone(), window, cx));
            shell
        });
        let open = |cx: &mut TestAppContext, id: &str| {
            let show = |shell: &mut Shell, _: &mut Window, cx: &mut Context<Shell>| {
                shell.reveal_alert(id, cx);
            };
            window.update(cx, show).unwrap();
        };
        let watched = |cx: &mut TestAppContext| {
            let on = window.update(cx, |shell, _, _| {
                let on = shell.watched_server()?.name.clone();
                Some((on, shell.watched()?.1.clone()))
            });
            on.unwrap()
        };
        let [one, two] = machines.each_ref().map(|m| Some((m.name(), m.tab.clone())));
        open(cx, &ids[1]);
        let ready = |shell: &mut Shell, window: &mut Window, cx: &mut Context<Shell>| {
            let mut frame = crate::Frame::default();
            frame.opened(Tab("own".into()));
            shell.update(Update::Ready(frame, None, None, None), window, cx);
        };
        window.update(cx, ready).unwrap();
        assert_eq!(watched(cx), None);
        until(&runtime, cx, "the second server's tab shows", |cx| {
            watched(cx) == two
        });
        until(&runtime, cx, "the first server answers too", |cx| {
            let heard = servers.read_with(cx, |servers, _| servers.heard());
            heard.iter().all(|(_, said)| said.is_some())
        });
        open(cx, &ids[0]);
        assert_eq!(watched(cx), one);

        // Before the server answers, the person takes control, chooses another
        // tab, or opens an alert of this computer.
        let name = machines[1].name();
        let second = servers.read_with(cx, |servers, _| servers.id_of(&name).unwrap());
        let acts: [fn(&mut Shell, &mut Context<Shell>); 3] = [
            |shell, _| shell.watching.as_mut().unwrap().driving = true,
            |shell, cx| shell.stop_watching(cx),
            |shell, cx| shell.reveal_alert("w1/h1", cx),
        ];
        for act in acts {
            open(cx, &ids[0]);
            assert_eq!(watched(cx), one);
            servers.update(cx, |servers, cx| servers.ask_again(second, cx));
            open(cx, &ids[1]);
            window.update(cx, |shell, _, cx| act(shell, cx)).unwrap();
            let chosen = watched(cx);
            until(&runtime, cx, "the second server answers again", |cx| {
                let heard = servers.read_with(cx, |servers, _| servers.heard());
                heard.iter().all(|(_, said)| said.is_some())
            });
            assert_eq!(watched(cx), chosen);
        }
        // Another of the window's own tabs, with none watched.
        let select = |cx: &mut TestAppContext, tab: &str| {
            let tab = Tab(tab.into());
            let select = |shell: &mut Shell, _: &mut Window, cx: &mut Context<Shell>| {
                shell.stop_watching(cx);
                shell.connected = true;
                shell.frame.opened(tab.clone());
                shell.frame.tabs.select(&tab);
                assert!(shell.on_screen().is_some());
            };
            window.update(cx, select).unwrap();
        };
        select(cx, "own1");
        servers.update(cx, |servers, cx| servers.ask_again(second, cx));
        open(cx, &ids[1]);
        select(cx, "own2");
        until(&runtime, cx, "the second server answers again", |cx| {
            let heard = servers.read_with(cx, |servers, _| servers.heard());
            heard.iter().all(|(_, said)| said.is_some())
        });
        assert_eq!(watched(cx), None);
        // From the start page, which has no tab, to an agent's; and the same
        // in a window that was still starting.
        for connected in [true, false] {
            let home = |shell: &mut Shell, _: &mut Window, cx: &mut Context<Shell>| {
                shell.stop_watching(cx);
                shell.connected = connected;
                shell.frame = crate::Frame::default();
                assert!(shell.on_screen().is_none());
            };
            window.update(cx, home).unwrap();
            servers.update(cx, |servers, cx| servers.ask_again(second, cx));
            open(cx, &ids[1]);
            if !connected {
                window.update(cx, ready).unwrap();
            }
            let watch = |shell: &mut Shell, _: &mut Window, cx: &mut Context<Shell>| {
                shell.watch_tab("w9".into(), Tab("t9".into()), "Watching".into(), cx);
            };
            window.update(cx, watch).unwrap();
            until(&runtime, cx, "the second server answers again", |cx| {
                let heard = servers.read_with(cx, |servers, _| servers.heard());
                heard.iter().all(|(_, said)| said.is_some())
            });
            let session = window.update(cx, |shell, _, _| shell.watched().unwrap().0.to_owned());
            assert_eq!(session.unwrap(), "w9", "{connected}");
        }
        open(cx, &ids[0]);
        let local = window.update(cx, |shell, _, _| shell.reveal.is_some());
        assert!(!local.unwrap(), "the last alert counts");

        // One that ended leads to its server, and one on a server that left
        // the list nowhere.
        let ended = format!("{}0", ids[1]);
        window
            .update(cx, |shell, _, _| shell.sidebar_collapsed = true)
            .unwrap();
        let folded = || {
            let kept = crate::servers::load(here.path()).unwrap();
            kept.iter().map(|kept| !kept.open).collect::<Vec<_>>()
        };
        assert_eq!(folded(), [false, true]);
        open(cx, &ended);
        assert_eq!(watched(cx), one);
        let collapsed = window.update(cx, |shell, _, _| shell.sidebar_collapsed);
        assert!(!collapsed.unwrap());
        assert_eq!(folded(), [false, false]);
        servers.update(cx, |servers, cx| {
            let id = servers.id_of(&machines[1].name()).unwrap();
            servers.take_off(id, cx);
        });
        open(cx, &ids[1]);
        assert_eq!(watched(cx), one);
    }

    #[gpui::test]
    fn the_keys_go_back_to_where_they_were_before_the_form(cx: &mut TestAppContext) {
        cx.update(crate::ui::init);
        let runtime = tokio::runtime::Builder::new_current_thread();
        let runtime = { runtime }.build().unwrap();
        let tasks = runtime.handle().clone();
        let servers = cx.new(|cx| Servers::new(None, tasks, ssh, cx));
        let (actions, _commands) = mpsc::channel(8);
        let (shell, cx) = cx.add_window_view(|window, cx| {
            let (_, updates) = mpsc::channel(1);
            let mut shell = Shell::new(window, cx, actions, updates, None);
            shell.connected = true;
            shell.frame.opened(Tab("t1".into()));
            shell.servers = Some(ServersUi::on(servers, window, cx));
            shell
        });
        cx.simulate_resize(gpui::size(gpui::px(900.), gpui::px(700.)));
        cx.run_until_parked();
        let click = |cx: &mut gpui::VisualTestContext, name: &'static str| {
            let at = cx.debug_bounds(name).expect(name).center();
            cx.simulate_click(at, gpui::Modifiers::none());
            cx.run_until_parked();
        };
        let add = |cx: &mut gpui::VisualTestContext| {
            click(cx, "add-server-hint");
            cx.simulate_input("dev");
            assert!(cx.debug_bounds("server-form").is_some());
        };
        let address = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| shell.read(cx).address_has_focus(window, cx))
        };
        let page = |cx: &mut gpui::VisualTestContext| {
            shell.read_with(cx, |shell, _| shell.page_should_have_focus)
        };

        cx.update(|window, cx| shell.update(cx, |shell, cx| shell.focus_address(window, cx)));
        add(cx);
        assert!(!address(cx));
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert!(address(cx) && !page(cx));

        cx.update(|window, cx| shell.update(cx, |shell, cx| shell.focus_page(window, cx)));
        cx.run_until_parked();
        add(cx);
        assert!(!page(cx));
        // The first press on a button takes the keys from the field already.
        click(cx, "server-form");
        click(cx, "save-server");
        assert!(cx.debug_bounds("server-form").is_none());
        assert!(page(cx) && !address(cx));

        // Another tab came up while it is open, or its own closed.
        for tabs in [&["t1", "t2"][..], &["t3"]] {
            cx.update(|window, cx| shell.update(cx, |shell, cx| shell.focus_page(window, cx)));
            add(cx);
            shell.update(cx, |shell, cx| {
                shell.frame = crate::Frame::default();
                for tab in tabs {
                    shell.frame.opened(Tab((*tab).into()));
                    shell.frame.tabs.select(&Tab((*tab).into()));
                }
                cx.notify();
            });
            cx.run_until_parked();
            cx.simulate_keystrokes("escape");
            cx.run_until_parked();
            assert!(!page(cx) && !address(cx), "{tabs:?}");
            shell.update(cx, |shell, _| {
                shell.frame = crate::Frame::default();
                shell.frame.opened(Tab("t1".into()));
            });
        }

        // The person types an address and comes back to the form.
        cx.update(|window, cx| shell.update(cx, |shell, cx| shell.focus_page(window, cx)));
        add(cx);
        cx.update(|window, cx| shell.update(cx, |shell, cx| shell.focus_address(window, cx)));
        cx.run_until_parked();
        click(cx, "server-form");
        click(cx, "add-server-hint");
        // From its field to Cancel.
        cx.update(|window, cx| window.focus_next(cx));
        cx.run_until_parked();
        cx.simulate_keystrokes("enter");
        let keystroke = gpui::Keystroke::parse("enter").unwrap();
        cx.simulate_event(gpui::KeyUpEvent { keystroke });
        cx.run_until_parked();
        assert!(cx.debug_bounds("server-form").is_none());
        assert!(address(cx) && !page(cx));

        // A field that went.
        cx.update(|window, cx| shell.update(cx, |shell, cx| shell.focus_address(window, cx)));
        add(cx);
        cx.update(|window, cx| {
            shell.update(cx, |shell, cx| shell.toggle_history(window, cx));
        });
        let view = shell.read_with(cx, |shell, _| shell.servers.as_ref().unwrap().view.clone());
        cx.run_until_parked();
        view.update(cx, |view, cx| view.close_form(cx));
        cx.run_until_parked();
        assert!(!page(cx) && !address(cx));
        cx.update(|window, cx| {
            shell.update(cx, |shell, cx| shell.leave_history(window, cx));
        });
        cx.run_until_parked();

        // The person goes on elsewhere while it is open.
        add(cx);
        cx.update(|window, cx| shell.update(cx, |shell, cx| shell.focus_address(window, cx)));
        view.update(cx, |view, cx| view.close_form(cx));
        cx.run_until_parked();
        assert!(address(cx) && !page(cx));
    }

    /// An `ssh` could ask the person for a key at any other time.
    #[gpui::test]
    fn a_list_that_shows_again_asks_the_servers_that_failed(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        cx.update(crate::ui::init);
        let mut runtime = tokio::runtime::Builder::new_current_thread();
        let runtime = runtime.enable_all().build().unwrap();
        let here = tempfile::tempdir().unwrap();
        let name = here.path().join("server").display().to_string();
        crate::servers::change(here.path(), |servers| {
            servers.push(Server::new(&name));
            Ok(())
        })
        .unwrap();
        // Leaves a line beside the server's name for each start.
        fn refuses(server: &Server) -> Result<RemoteEndpoint, String> {
            let script = r#"
                while [ "$1" != -- ]; do shift; done
                echo >> "$2.log"
                echo 'debug1: SSH2_MSG_SERVICE_ACCEPT received' >&2
                exit 255"#;
            let endpoint = server.endpoint()?;
            Ok(endpoint.with_ssh("/bin/sh", ["-c", script, "ssh"]))
        }
        let (dir, tasks) = (Some(here.path().to_owned()), runtime.handle().clone());
        let servers = cx.new(|cx| Servers::new(dir.clone(), tasks, refuses, cx));
        let (actions, _commands) = mpsc::channel(32);
        let window = cx.add_window(|window, cx| {
            let (_, updates) = mpsc::channel(1);
            let mut shell = Shell::new(window, cx, actions, updates, None);
            shell.preferences = dir;
            shell.servers = Some(ServersUi::on(servers.clone(), window, cx));
            shell
        });
        let log = format!("{name}.log");
        let starts = || std::fs::read_to_string(&log).map_or(0, |log| log.lines().count());
        let failed = |cx: &mut TestAppContext| {
            servers.read_with(cx, |servers, _| servers.answers().contains("sign_in: true"))
        };
        until(&runtime, cx, "the server refuses", |cx| failed(cx));
        assert_eq!(starts(), 1);

        type Act = fn(&mut Shell, &mut Window, &mut Context<Shell>);
        let sidebar: Act = |shell, _, cx| shell.toggle_sidebar(cx);
        let settings: Act = |shell, window, cx| shell.toggle_settings(window, cx);
        for (act, times, what) in [
            (sidebar, 1, "the sidebar is hidden"),
            (sidebar, 2, "the sidebar shows"),
            (settings, 2, "Settings cover the list"),
            (sidebar, 2, "the sidebar is hidden in Settings"),
            (sidebar, 2, "the sidebar shows in Settings"),
            (settings, 3, "Settings are closed"),
        ] {
            window.update(cx, act).unwrap();
            let acted = Instant::now();
            until(&runtime, cx, what, |_| {
                starts() == times && acted.elapsed() > Duration::from_millis(500)
            });
        }
    }

    /// Setting another login up changes nothing for the open connection.
    #[test]
    fn the_login_is_the_one_that_the_connection_was_made_with() {
        let machine = Machine::new();
        let file = format!("{}.login", machine.name());
        let endpoint = ssh(&Server::new(&machine.name())).unwrap();
        machine.runtime.block_on(async {
            let (again, (answers, mut answered)) = (Arc::new(Notify::new()), watch::channel(None));
            std::fs::write(&file, "user alice\n").unwrap();
            tokio::spawn(follow(endpoint, again.clone(), answers));
            for setup in ["user bob\n", "user carol\n"] {
                let answer = tokio::time::timeout(Duration::from_secs(20), answered.changed());
                answer.await.expect("an answer").unwrap();
                match &*answered.borrow_and_update() {
                    Some(Answer::Sessions { login, .. }) => {
                        assert_eq!(login.as_deref(), Some("alice"));
                    }
                    other => panic!("{other:?}"),
                }
                std::fs::write(&file, setup).unwrap();
                again.notify_one();
            }
        });
    }

    /// Without the list no alert would come from there.
    #[test]
    fn after_a_refused_sign_in_the_list_goes_on_with_the_persons_next_one() {
        let machine = Machine::new();
        let refuses = machine.dir.path().join("refuses");
        std::fs::write(&refuses, "").unwrap();
        let script = format!(
            r#"if [ -e '{}' ]; then
                   echo 'debug1: SSH2_MSG_SERVICE_ACCEPT received' >&2
                   exit 255
               fi
               [ "$1" = -G ] && exit
               while [ "$1" != -- ]; do shift; done
               exec /usr/bin/nc -U "$2""#,
            refuses.display()
        );
        let endpoint = Server::new(&machine.name()).endpoint().unwrap();
        let endpoint = endpoint.with_ssh("/bin/sh", ["-c", &script, "ssh"]);
        machine.runtime.block_on(async {
            let (answers, mut answered) = watch::channel(None);
            tokio::spawn(follow(endpoint.clone(), Arc::default(), answers));
            let mut answer = async |within| {
                let changed = tokio::time::timeout(Duration::from_secs(within), answered.changed());
                changed.await.ok()?.unwrap();
                answered.borrow_and_update().clone()
            };
            let refused = answer(20).await;
            assert!(matches!(refused, Some(Answer::Failed(failure)) if failure.sign_in));
            std::fs::remove_file(&refuses).unwrap();
            assert_eq!(answer(7).await, None, "it signs in by itself");
            // As a tab does that the person watches there.
            endpoint.list_sessions().await.unwrap();
            assert!(matches!(answer(20).await, Some(Answer::Sessions { .. })));
        });
    }

    /// An Undo clicked right after End comes after it, and none of them, nor a
    /// watch, is about a session that got the id since it was listed.
    #[test]
    fn changes_come_in_turn_and_only_to_the_session_that_was_listed() {
        let machine = Machine::new();
        let endpoint = ssh(&Server::new(&machine.name())).unwrap();
        machine.runtime.block_on(async {
            let listed = endpoint.list_sessions().await.unwrap().remove(0);
            let key = |created_ms| SessionKey {
                id: listed.id.clone(),
                created_ms,
            };
            let (now, before) = (key(listed.created_ms), key(listed.created_ms - 1));
            let (changes, asked) = mpsc::unbounded_channel();
            tokio::spawn(change_sessions(endpoint.clone(), Arc::default(), asked));
            let ask = |session: &SessionKey, change: fn(String) -> Change| {
                let (done, answer) = oneshot::channel();
                let asked = Asked {
                    session: session.clone(),
                    change: change(session.id.clone()),
                    done,
                };
                changes.send(asked).ok().unwrap();
                async move { answer.await.unwrap() }
            };
            let state = async || endpoint.list_sessions().await.unwrap()[0].state;

            let (end, undo) = (ask(&now, Change::End), ask(&now, Change::CancelEnd));
            assert_eq!((end.await, undo.await), (Ok(()), Ok(())));
            assert_eq!(state().await, SessionState::Active);

            assert_eq!(ask(&before, Change::End).await, Ok(()), "it is gone");
            assert!(ask(&before, Change::CancelEnd).await.is_err());
            assert_eq!(state().await, SessionState::Active, "the new one goes on");

            let (updates, mut told) = mpsc::channel(8);
            let (_stop, stop) = oneshot::channel();
            let (_drive, drive) = mpsc::unbounded_channel();
            let start = WatchStart {
                session: before.id.clone(),
                tab: machine.tab.clone(),
                slot: Arc::default(),
                stop,
                drive,
                files: None,
            };
            let there = endpoint.for_session(&before.id, before.created_ms);
            tokio::spawn(start.run(there, updates));
            match told.recv().await {
                Some(Update::Watch(_, WatchUpdate::Ended(why))) => {
                    assert_eq!(why, "The watched session ended.");
                }
                _ => panic!("nothing of the new session shows"),
            }
        });
    }

    /// Two servers and this computer have the same session and tab ids. The
    /// person's input reaches the tab they see, and a server hears nothing
    /// but what a viewer asks.
    #[gpui::test]
    fn the_person_helps_on_the_server_they_picked(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        cx.update(crate::ui::init);
        let here = tempfile::tempdir().unwrap();
        let mut runtime = tokio::runtime::Builder::new_current_thread();
        let runtime = runtime.enable_all().build().unwrap();
        let (mut one, mut two) = (Machine::new(), Machine::new());
        assert_eq!((&one.session, &one.tab), (&two.session, &two.tab));
        let kept = [&one, &two].map(|machine| Server::new(&machine.name()));
        let state: &Path = here.path();
        crate::servers::change(state, |servers| {
            servers.extend(kept);
            Ok(())
        })
        .unwrap();

        let (dir, tasks) = (Some(state.to_owned()), runtime.handle().clone());
        let servers = cx.new(|cx| Servers::new(dir, tasks, ssh, cx));
        let (actions, mut commands) = mpsc::channel(32);
        let window = cx.add_window(|window, cx| {
            let (_, updates) = mpsc::channel(1);
            let mut shell = Shell::new(window, cx, actions, updates, None);
            shell.connected = true;
            shell.servers = Some(ServersUi::on(servers, window, cx));
            shell
        });
        let view = window
            .update(cx, |shell, _, _| {
                shell.servers.as_ref().unwrap().view.clone()
            })
            .unwrap();
        until(&runtime, cx, "both servers list their session", |cx| {
            cx.read(|cx| view.read(cx).listed(cx)) == [1, 1]
        });

        // This computer's tab of the same name is another one.
        let banner = "Watching".to_owned();
        let (session, tab) = (two.session.clone(), two.tab.clone());
        window
            .update(cx, |shell, _, cx| shell.watch_tab(session, tab, banner, cx))
            .unwrap();
        let mut asked_here = || {
            let asked = std::iter::from_fn(|| commands.try_recv().ok());
            asked.filter(|c| matches!(c, Command::Watch(_))).count()
        };
        assert_eq!(asked_here(), 1);
        // This computer's service is not needed for one on a server.
        window
            .update(cx, |shell, window, cx| {
                shell.update(Update::Disconnected("stopped".into()), window, cx);
                assert!(shell.watched().is_none());
            })
            .unwrap();
        cx.update_entity(&view, |view, cx| view.watch(1, cx));
        cx.run_until_parked();
        let error = window.update(cx, |shell, _, _| shell.error.clone());
        assert_eq!(error.unwrap().as_deref(), Some("stopped"), "it still is");
        let click = DriveInput::Click {
            x: 10.,
            y: 10.,
            count: 1,
            extend: false,
        };
        window
            .update(cx, |shell, _, cx| {
                assert!(shell.watched_here().is_none());
                assert!(!shell.takes_notes());
                assert!(!shell.records(shell.watching.as_ref().unwrap(), cx));
                let drive = shell.watch_drive().unwrap();
                drive.send(DriveCommand::Input(click)).unwrap();
            })
            .unwrap();
        until(&runtime, cx, "the person takes the tab", |cx| {
            window.update(cx, |shell, _, _| shell.driving()).unwrap()
        });
        assert_eq!(asked_here(), 0);
        // The keys go back to its page after the form.
        let keys = |cx: &mut TestAppContext| {
            let has = |shell: &mut Shell, window: &mut Window, cx: &mut Context<Shell>| {
                shell.page_keys.read(cx).focus.is_focused(window)
            };
            window.update(cx, has).unwrap()
        };
        window
            .update(cx, |shell, window, cx| {
                let focus = shell.page_keys.read(cx).focus.clone();
                focus.focus(window, cx);
                shell.remember_keys(window, cx);
                shell.take_keys(window, cx);
                shell.add_server(window, cx);
            })
            .unwrap();
        cx.run_until_parked();
        assert!(!keys(cx));
        cx.update_entity(&view, |view, cx| view.close_form(cx));
        cx.run_until_parked();
        assert!(keys(cx));
        // Its service comes back and goes again, with another tab each time.
        window
            .update(cx, |shell, window, cx| {
                let mut frame = crate::Frame::default();
                frame.opened(Tab("new".into()));
                let ready = Update::Ready(frame, None, None, None);
                shell.update(ready, window, cx);
                assert!(shell.driving());
                shell.update(Update::Disconnected("stopped".into()), window, cx);
                assert!(shell.driving());
                // And another try fails.
                shell.update(Update::Disconnected("not found".into()), window, cx);
                assert!(shell.driving());
                // One without a tab, which shows Home once the watch stops.
                let ready = Update::Ready(crate::Frame::default(), None, None, None);
                shell.update(ready, window, cx);
                assert!(shell.driving() && shell.home.is_some());
            })
            .unwrap();
        cx.run_until_parked();
        assert!(two.held_by_the_person());
        assert!(!one.held_by_the_person(), "of the other server");

        // The person takes the server off the list: the agent has its tab.
        cx.update_entity(&view, |view, cx| view.take_off(1, cx));
        cx.run_until_parked();
        assert!(
            window
                .update(cx, |shell, _, _| shell.watched().is_none())
                .unwrap()
        );
        until(&runtime, cx, "the agent has its tab back", |_| {
            !two.held_by_the_person()
        });

        let asked = two.asked.lock().unwrap();
        // `get_browser_app` only keeps the connection alive.
        let viewer = ["drive", "get_browser_app", "list_sessions", "watch"];
        assert!(asked.contains("drive"), "{asked:?}");
        assert!(
            asked.iter().all(|op| viewer.contains(&op.as_str())),
            "{asked:?}"
        );
    }
}
