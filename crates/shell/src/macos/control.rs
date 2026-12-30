//! The window's tabs through the kit's one interface (#536): its own WebKit
//! tabs, the person's Chromium and WebKit tabs that no service knows, and
//! the agent's tab it shows. [`Shell::tabs_of`] is where a tab's kind picks
//! the way to it; the buttons, menus and keys only say what they want.

use clast_browser_kit::tabs::{Ability, Load, Surface, TabCommand, TabControl, TabRow};
use clast_browser_sdk::{DriveInput, Tab};
use clast_browser_view::ViewNavigation;
use gpui::{Context, Window};

use super::page_slot::focus_chrome;
use super::watch::DriveCommand;
use super::{Shell, personal};
use crate::Action;
use crate::ui::servers::ServerId;

/// Whose a tab is. Tab ids are only unique within one of them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    /// The window's workspace.
    Window,
    /// The person's alone, outside the service.
    Personal,
    /// An agent's, in the session of this id.
    Agent(String),
    /// An agent's, in the session of this id on a server.
    Server(ServerId, String),
}

/// The tab on screen.
pub(super) type OnScreen = (Kind, Tab);

pub(super) fn view_navigation(load: Load) -> ViewNavigation {
    match load {
        Load::Address(url) => ViewNavigation::Address(url),
        Load::Back => ViewNavigation::Back,
        Load::Forward => ViewNavigation::Forward,
        Load::Reload => ViewNavigation::Reload,
    }
}

struct WindowTabs<'a, 'b> {
    shell: &'a mut Shell,
    cx: &'a mut Context<'b, Shell>,
}

impl TabControl for WindowTabs<'_, '_> {
    fn surface(&self) -> Surface {
        Surface::Native
    }

    fn supports(&self, ability: Ability) -> bool {
        self.shell.frame.abilities().supports(ability)
    }

    fn send(&mut self, command: TabCommand) -> Result<(), String> {
        if self.shell.send(Action::Tab(command), self.cx) {
            return Ok(());
        }
        Err(self.shell.error.take().unwrap_or_default())
    }
}

/// The tabs of the personal Chromium. Its worker holds the engine.
struct ChromiumTabs<'a, 'b> {
    shell: &'a mut Shell,
    window: &'a mut Window,
    cx: &'a mut Context<'b, Shell>,
}

impl TabControl for ChromiumTabs<'_, '_> {
    fn surface(&self) -> Surface {
        Surface::Streamed
    }

    fn supports(&self, _ability: Ability) -> bool {
        true
    }

    fn send(&mut self, command: TabCommand) -> Result<(), String> {
        if let TabCommand::Select(tab) = command {
            self.shell.select_personal(tab, self.window, self.cx);
            // The worker could not take the request to show it.
            return self.shell.error.take().map_or(Ok(()), Err);
        }
        self.shell.personal.send(personal::Request::Tab(command))
    }
}

/// One personal WebKit page, which this process holds.
struct PrivateWebKit<'a, 'b> {
    shell: &'a mut Shell,
    window: &'a mut Window,
    cx: &'a mut Context<'b, Shell>,
}

impl TabControl for PrivateWebKit<'_, '_> {
    fn surface(&self) -> Surface {
        Surface::Native
    }

    /// Only "Open in Other Engine" opens one, after its question.
    fn supports(&self, ability: Ability) -> bool {
        ability != Ability::Open
    }

    fn send(&mut self, command: TabCommand) -> Result<(), String> {
        match command {
            TabCommand::Open(_) => {}
            TabCommand::Select(tab) => self.shell.select_personal(tab, self.window, self.cx),
            TabCommand::Close(tab) => self.shell.personal_closed(&tab, self.window, self.cx),
            TabCommand::Load(tab, load) => {
                self.shell.load_private_webkit(&tab, Some(load), self.cx)
            }
            TabCommand::Stop(tab) => self.shell.load_private_webkit(&tab, None, self.cx),
        }
        Ok(())
    }
}

/// The agent's tab on screen. Using it takes it from the agent.
struct AgentTab<'a> {
    shell: &'a mut Shell,
}

impl TabControl for AgentTab<'_> {
    fn surface(&self) -> Surface {
        match self.shell.showing {
            Some(_) => Surface::Native,
            None => Surface::Streamed,
        }
    }

    /// The sessions section picks the tab, and its agent opens and closes it.
    fn supports(&self, ability: Ability) -> bool {
        match ability {
            Ability::Open | Ability::Select | Ability::Close => false,
            // A page mounted from the backstage has no stop to call.
            Ability::Stop => self.surface() == Surface::Streamed,
            Ability::Go | Ability::Back | Ability::Forward | Ability::Reload => true,
        }
    }

    fn send(&mut self, command: TabCommand) -> Result<(), String> {
        const GONE: &str = "The tab is no longer on screen.";
        if let Some(showing) = &self.shell.showing {
            let view = self.shell.guest.page().ok_or(GONE)?;
            if let TabCommand::Load(_, load) = command {
                showing.navigate(view, load);
            }
            return Ok(());
        }
        let input = match command {
            TabCommand::Load(_, Load::Address(url)) => DriveInput::Navigate { url },
            TabCommand::Load(_, Load::Back) => DriveInput::Back,
            TabCommand::Load(_, Load::Forward) => DriveInput::Forward,
            TabCommand::Load(_, Load::Reload) => DriveInput::Reload,
            TabCommand::Stop(_) => DriveInput::Stop,
            TabCommand::Open(_) | TabCommand::Select(_) | TabCommand::Close(_) => return Ok(()),
        };
        let watching = self.shell.watching.as_ref().ok_or(GONE)?;
        let sent = watching.drive.send(DriveCommand::Input(input));
        sent.map_err(|_| GONE.into())
    }
}

impl Shell {
    /// The way to the tabs of `kind`, and to `tab` where they differ.
    pub(super) fn tabs_of<'a>(
        &'a mut self,
        kind: &Kind,
        tab: Option<&Tab>,
        window: &'a mut Window,
        cx: &'a mut Context<'_, Self>,
    ) -> Box<dyn TabControl + 'a> {
        let shell = self;
        match kind {
            Kind::Window => Box::new(WindowTabs { shell, cx }),
            Kind::Agent(_) | Kind::Server(..) => Box::new(AgentTab { shell }),
            Kind::Personal => match tab.and_then(|tab| shell.personal.page(tab)) {
                Some(page) if page.webkit.is_some() => {
                    Box::new(PrivateWebKit { shell, window, cx })
                }
                _ => Box::new(ChromiumTabs { shell, window, cx }),
            },
        }
    }

    /// Has the tabs of `kind` do `command`. If they cannot, the window says
    /// why and this is false.
    pub(super) fn control(
        &mut self,
        kind: &Kind,
        command: TabCommand,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if *kind == Kind::Window && !self.can_act() {
            return false;
        }
        self.go_on();
        let tab = command.tab().cloned();
        let result = self
            .tabs_of(kind, tab.as_ref(), window, cx)
            .control(command);
        cx.notify();
        match result {
            Ok(()) => true,
            Err(error) => {
                self.error = Some(error.to_string());
                false
            }
        }
    }

    /// Close Tab: leaves Settings or History, closes the tab on screen, or
    /// stops watching an agent's.
    pub(super) fn close_shown(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(ui) = &self.settings {
            // Settings stay once for a value they refuse, and say why.
            let view = ui.view.clone();
            if view.update(cx, |view, cx| view.save_typed(window, cx)) {
                self.take_keys(window, cx);
                self.toggle_settings(window, cx);
            }
        } else if self.history_open() {
            self.leave_history(window, cx);
        } else if self.home_visible() {
            self.leave_home(window, cx);
        } else if let Some(tab) = self.personal_tab().cloned() {
            self.control(&Kind::Personal, TabCommand::Close(tab), window, cx);
        } else if self.watched().is_some() {
            // Its agent closes it.
            self.take_keys(window, cx);
            self.stop_watching(cx);
        } else if let Some(page) = self.frame.active() {
            let close = TabCommand::Close(page.tab.clone());
            self.control(&Kind::Window, close, window, cx);
        }
    }

    /// Gives the window the keys before a view goes: a field that goes with
    /// it, as a note's, would take the window's shortcuts along.
    pub(super) fn take_keys(&self, window: &mut Window, cx: &mut Context<Self>) {
        focus_chrome(window);
        self.focus.focus(window, cx);
    }

    pub(super) fn on_screen(&self) -> Option<OnScreen> {
        if let Some(tab) = self.personal_tab() {
            return Some((Kind::Personal, tab.clone()));
        }
        if let Some((session, tab)) = self.watched() {
            let session = session.to_owned();
            let kind = match self.watched_server() {
                Some(on) => Kind::Server(on.id, session),
                None => Kind::Agent(session),
            };
            return Some((kind, tab.clone()));
        }
        self.own_page().map(|page| (Kind::Window, page.tab.clone()))
    }

    /// What the toolbar knows of the window's own or the personal page on
    /// screen.
    pub(super) fn page_row(&self) -> Option<&TabRow> {
        match self.personal_tab() {
            Some(tab) => self.personal.page(tab)?.row.as_ref(),
            None => self.own_page(),
        }
    }
}

#[cfg(test)]
mod tests {
    use clast_browser_kit::tabs::{Abilities, TabChange};
    use clast_browser_sdk::settings::{self as service, Key};
    use clast_browser_sdk::{Capability, WorkspaceCapabilities};
    use gpui::Focusable as _;
    use tokio::sync::mpsc;

    use super::super::{Command, Update};
    use super::*;
    use crate::sessions::SessionKey;

    use crate::ui::sessions::SessionsEvent;

    fn row(tab: &Tab, loading: bool) -> TabRow {
        let mut row = TabRow::new(tab.clone());
        row.can_go_back = true;
        row.loading = loading;
        row
    }

    #[gpui::test]
    #[cfg(debug_assertions)]
    fn the_same_buttons_control_every_tab_that_can_do_it(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let (actions, mut commands) = mpsc::channel(8);
        let (shell, cx) = cx.add_window_view(|window, cx| {
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });
        let (own, personal) = (Tab("t1".into()), Tab("personal".into()));
        let (requests, mut asked) = mpsc::channel(8);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        shell.update(cx, |shell, cx| {
            shell.connected = true;
            let worker = runtime.spawn(async {});
            shell.personal.connect((requests, worker), cx);
            shell.frame.opened(own.clone());
            cx.notify();
        });
        cx.run_until_parked();
        for button in ["toolbar-Back", "toolbar-Forward", "toolbar-Reload"] {
            assert!(cx.debug_bounds(button).is_some(), "{button}");
        }
        let press = |cx: &mut gpui::VisualTestContext, button: &'static str| {
            cx.run_until_parked();
            let at = cx.debug_bounds(button).expect(button).center();
            cx.simulate_click(at, gpui::Modifiers::none());
        };
        press(cx, "toolbar-Reload");
        assert!(matches!(
            commands.try_recv(),
            Ok(Command::Browser(Action::Tab(TabCommand::Load(tab, Load::Reload)))) if tab == own
        ));

        // A workspace whose browser has no history has no buttons for it.
        cx.update(|window, cx| {
            shell.update(cx, |shell, cx| {
                let can = vec![Capability::Open, Capability::Navigate];
                shell.frame.abilities = Abilities::from(&WorkspaceCapabilities::new(can));
                let back = TabCommand::Load(own.clone(), Load::Back);
                assert!(!shell.control(&Kind::Window, back, window, cx));
                assert_eq!(shell.error.as_deref(), Some("This tab cannot go back."));
            });
        });
        assert!(commands.try_recv().is_err());
        cx.run_until_parked();
        for button in ["toolbar-Back", "toolbar-Forward", "toolbar-Reload"] {
            assert!(cx.debug_bounds(button).is_none(), "{button}");
        }

        // The person's Chromium tab has them, and they reach Chromium.
        cx.update(|window, cx| {
            shell.update(cx, |shell, cx| {
                shell.personal_changed(TabChange::Opened(personal.clone()), window, cx);
                let loading = TabChange::Changed(row(&personal, true));
                shell.personal_changed(loading, window, cx);
            });
        });
        assert!(matches!(asked.try_recv(), Ok(personal::Request::Show(_))));
        press(cx, "toolbar-Back");
        assert!(matches!(
            asked.try_recv(),
            Ok(personal::Request::Tab(TabCommand::Load(tab, Load::Back))) if tab == personal
        ));
        assert!(cx.debug_bounds("toolbar-Reload").is_none());
        press(cx, "toolbar-Stop");
        assert!(matches!(
            asked.try_recv(),
            Ok(personal::Request::Tab(TabCommand::Stop(tab))) if tab == personal
        ));
        assert!(commands.try_recv().is_err(), "the service hears nothing");
    }

    #[gpui::test]
    fn an_agents_tab_loads_but_is_not_the_windows_to_close(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let (actions, mut commands) = mpsc::channel(8);
        let window = cx.add_window(move |window, cx| {
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });
        let tab = Tab("t1".into());
        window
            .update(cx, |shell, window, cx| {
                shell.connected = true;
                // The window's own tab has the same id.
                shell.frame.opened(tab.clone());
                shell.watch_tab("w1".into(), tab.clone(), "Watching".into(), cx);
                let Ok(Command::Watch(mut start)) = commands.try_recv() else {
                    panic!("expected a watch start")
                };
                let (kind, shown) = shell.on_screen().unwrap();
                assert_eq!((&kind, &shown), (&Kind::Agent("w1".into()), &tab));

                let reload = TabCommand::Load(tab.clone(), Load::Reload);
                assert!(shell.control(&kind, reload, window, cx));
                assert!(matches!(
                    start.drive.try_recv(),
                    Ok(DriveCommand::Input(DriveInput::Reload))
                ));
                let close = TabCommand::Close(tab.clone());
                assert!(!shell.control(&kind, close, window, cx));
                assert_eq!(shell.error.as_deref(), Some("This tab cannot be closed."));
                assert!(start.drive.try_recv().is_err());
                assert!(commands.try_recv().is_err(), "the own tab stays open");
                assert!(shell.watched().is_some());
            })
            .unwrap();
    }

    /// #912: ⌘W goes to what is on screen, and works again right after.
    #[gpui::test]
    fn close_tab_leaves_an_agents_tab_and_then_closes_the_windows_own(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            gpui_component::init(cx);
            super::super::bind_keys(cx);
        });
        let (actions, mut commands) = mpsc::channel(8);
        let (shell, cx) = cx.add_window_view(|window, cx| {
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });
        let tab = Tab("t1".into());
        shell.update(cx, |shell, cx| {
            shell.connected = true;
            // The window's own tab has the same id.
            shell.frame.opened(tab.clone());
            shell.watch_tab("w1".into(), tab.clone(), "Watching".into(), cx);
        });
        let Ok(Command::Watch(_start)) = commands.try_recv() else {
            panic!("expected a watch start")
        };
        cx.run_until_parked();
        // The person types in the agent's page.
        cx.update(|window, cx| {
            let keys = shell.read(cx).page_keys.read(cx).focus.clone();
            keys.focus(window, cx);
        });
        cx.run_until_parked();

        cx.simulate_keystrokes("cmd-w");
        assert!(commands.try_recv().is_err(), "the own tab stays open");
        cx.update(|window, cx| {
            let shell = shell.read(cx);
            assert_eq!(shell.on_screen(), Some((Kind::Window, tab.clone())));
            assert_eq!(shell.error, None);
            // Not left in a field that went with the agent's tab.
            assert!(shell.focus.is_focused(window));
        });

        cx.simulate_keystrokes("cmd-w");
        assert!(matches!(
            commands.try_recv(),
            Ok(Command::Browser(Action::Tab(TabCommand::Close(closed)))) if closed == tab
        ));
    }

    /// #994: ⌘W leaves Settings and History, whose fields have the keys, and
    /// a second one acts on what then shows.
    #[gpui::test]
    fn close_tab_leaves_settings_and_history_first(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            gpui_component::init(cx);
            super::super::bind_keys(cx);
        });
        let dir = tempfile::tempdir().unwrap();
        let preferences = Some(dir.path().to_owned());
        let (actions, mut commands) = mpsc::channel(32);
        let (shell, cx) = cx.add_window_view(|window, cx| {
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, preferences)
        });
        let tab = Tab("t1".into());
        shell.update(cx, |shell, _| {
            shell.connected = true;
            shell.frame.opened(tab.clone());
        });
        let mut closed = || {
            let mut closed = Vec::new();
            while let Ok(command) = commands.try_recv() {
                if let Command::Browser(Action::Tab(TabCommand::Close(tab))) = command {
                    closed.push(tab);
                }
            }
            closed
        };
        let covers = |shell: &Shell| (shell.settings_open(), shell.history_open());

        let max_loaded = |shell: &Shell, cx: &gpui::App| {
            let view = &shell.settings.as_ref().unwrap().view;
            view.read(cx).field(Key::MaxLoaded)
        };
        let press = |cx: &mut gpui::VisualTestContext| {
            cx.run_until_parked();
            cx.simulate_keystrokes("cmd-w");
            cx.run_until_parked();
        };
        // Opened from the address bar, and with the keys in a field or not.
        let ways = [true, false].map(|settings| [true, false].map(|field| (settings, field)));
        for home in [false, true] {
            for (settings, field) in ways.concat() {
                shell.update_in(cx, |shell, window, cx| {
                    if home && shell.home.is_none() {
                        shell.show_home(window, cx);
                    }
                    shell.focus_address(window, cx);
                    if settings {
                        assert!(shell.show_settings(window, cx));
                    } else {
                        shell.toggle_history(window, cx);
                    }
                });
                cx.run_until_parked();
                shell.update_in(cx, |shell, window, cx| {
                    let handle = match shell.history_view() {
                        Some(view) => view.focus_handle(cx),
                        None => max_loaded(shell, cx).focus_handle(cx),
                    };
                    if field {
                        handle.focus(window, cx);
                    }
                });
                press(cx);
                shell.read_with(cx, |shell, _| {
                    assert_eq!(covers(shell), (false, false));
                    assert_eq!(shell.home_visible(), home, "what was behind shows");
                });
                assert_eq!(closed(), []);
            }
        }
        press(cx);
        assert!(!shell.read_with(cx, |shell, _| shell.home_visible()));
        assert_eq!(closed(), []);

        // What was typed and not saved yet is saved, or says why not, once.
        let saved = || {
            let file = service::File::read(dir.path()).unwrap();
            file.get(Key::MaxLoaded).map(str::to_owned)
        };
        for (text, tries) in [("4", 1), ("many", 2)] {
            shell.update_in(cx, |shell, window, cx| {
                assert!(shell.show_settings(window, cx));
                max_loaded(shell, cx).update(cx, |input, cx| {
                    input.focus(window, cx);
                    input.set_value("", window, cx);
                    input.insert(text.to_owned(), window, cx);
                });
            });
            for left in 1..=tries {
                press(cx);
                let open = shell.read_with(cx, |shell, _| shell.settings_open());
                assert_eq!(open, left < tries, "{text}, {left}");
            }
            assert_eq!(saved().as_deref(), Some("4"));
        }
        assert_eq!(closed(), []);
        press(cx);
        assert_eq!(closed(), [tab]);
    }

    /// An agent's tab picked in the sessions section shows, not History.
    #[gpui::test]
    fn picking_an_agents_tab_leaves_history(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            gpui_component::init(cx);
            super::super::bind_keys(cx);
        });
        let (actions, _commands) = mpsc::channel(32);
        let (shell, cx) = cx.add_window_view(|window, cx| {
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });
        let tab = Tab("t1".into());
        shell.update_in(cx, |shell, window, cx| {
            shell.connected = true;
            shell.toggle_history(window, cx);
            shell
                .history_view()
                .unwrap()
                .focus_handle(cx)
                .focus(window, cx);
            let session = SessionKey {
                id: "w1".into(),
                created_ms: 1,
            };
            shell.sessions.view.update(cx, |_, cx| {
                cx.emit(SessionsEvent::Watch {
                    session,
                    tab: tab.clone(),
                    banner: "Watching".into(),
                });
            });
        });
        cx.run_until_parked();
        shell.read_with(cx, |shell, _| {
            assert!(!shell.history_open());
            assert_eq!(shell.watched(), Some(("w1", &tab)));
        });
        cx.simulate_keystrokes("cmd-w");
        assert!(shell.read_with(cx, |shell, _| shell.watched().is_none()));
    }

    /// #723: a tab of the window's own picked in the sidebar shows, not
    /// History, also when it was the selected one.
    #[gpui::test]
    #[cfg(debug_assertions)]
    fn picking_a_tab_leaves_history(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            gpui_component::init(cx);
            super::super::bind_keys(cx);
        });
        let (actions, mut commands) = mpsc::channel(32);
        let (shell, cx) = cx.add_window_view(|window, cx| {
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });
        shell.update(cx, |shell, cx| {
            shell.connected = true;
            for tab in ["t1", "t2"] {
                shell.frame.opened(Tab(tab.into()));
            }
            cx.notify();
        });
        cx.run_until_parked();
        for (cross, picked, home) in [
            ("close-t1", "t1", false),
            ("close-t2", "t2", false),
            ("close-t2", "t2", true),
        ] {
            shell.update_in(cx, |shell, window, cx| {
                if home {
                    shell.show_home(window, cx);
                }
                shell.toggle_history(window, cx);
                let view = shell.history_view().unwrap();
                view.focus_handle(cx).focus(window, cx);
            });
            cx.run_until_parked();
            while commands.try_recv().is_ok() {}
            let beside = cx.debug_bounds(cross).expect(cross).origin
                - gpui::point(gpui::px(4.), gpui::px(0.));
            cx.simulate_click(beside, gpui::Modifiers::none());
            cx.run_until_parked();
            assert!(matches!(
                commands.try_recv(),
                Ok(Command::Browser(Action::Tab(TabCommand::Select(tab)))) if tab.0 == picked
            ));
            assert!(!shell.read_with(cx, |shell, _| shell.history_open()));
            shell.update_in(cx, |shell, window, cx| {
                let mut frame = shell.frame.clone();
                assert!(frame.tabs.select(&Tab(picked.into())));
                shell.update(Update::Selected(frame), window, cx);
            });
            cx.run_until_parked();
            shell.read_with(cx, |shell, _| {
                assert_eq!(shell.on_screen(), Some((Kind::Window, Tab(picked.into()))));
                assert!(!shell.home_visible() && !shell.history_open());
            });
            // The window has its shortcuts.
            for open in [true, false] {
                cx.simulate_keystrokes("cmd-y");
                assert_eq!(shell.read_with(cx, |shell, _| shell.history_open()), open);
            }
        }
    }

    /// #723: Settings and History draw neither the address nor the page, so
    /// neither gets the keys, and the shortcuts still work.
    #[gpui::test]
    fn settings_and_history_keep_the_keys(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            gpui_component::init(cx);
            super::super::bind_keys(cx);
        });
        let dir = tempfile::tempdir().unwrap();
        let preferences = Some(dir.path().to_owned());
        let (actions, _commands) = mpsc::channel(32);
        let (shell, cx) = cx.add_window_view(|window, cx| {
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, preferences)
        });
        shell.update_in(cx, |shell, window, cx| {
            shell.connected = true;
            shell.frame.opened(Tab("t1".into()));
            shell.take_keys(window, cx);
        });
        for (open, close, covers) in [
            ("cmd-y", "cmd-y", (false, true)),
            ("cmd-,", "cmd-w", (true, false)),
        ] {
            for keys in ["cmd-l", "cmd-shift-l"] {
                cx.simulate_keystrokes(open);
                cx.run_until_parked();
                let field = shell.read_with(cx, |shell, cx| match shell.history_view() {
                    Some(view) => view.focus_handle(cx),
                    None => {
                        let view = &shell.settings.as_ref().unwrap().view;
                        view.read(cx).field(Key::MaxLoaded).focus_handle(cx)
                    }
                });
                cx.update(|window, cx| field.focus(window, cx));
                cx.run_until_parked();
                cx.simulate_keystrokes(keys);
                cx.run_until_parked();
                shell.read_with(cx, |shell, _| {
                    let open = (shell.settings_open(), shell.history_open());
                    assert_eq!(open, covers, "{keys}");
                    assert!(!shell.page_should_have_focus, "{keys}");
                });
                assert!(cx.update(|window, _| field.is_focused(window)), "{keys}");
                cx.simulate_keystrokes(close);
                cx.run_until_parked();
                shell.read_with(cx, |shell, _| {
                    let open = (shell.settings_open(), shell.history_open());
                    assert_eq!(open, (false, false), "{close} after {keys}");
                });
            }
        }
    }

    /// #914: the × is on the row, where a click selects the tab.
    #[gpui::test]
    #[cfg(debug_assertions)]
    fn the_cross_on_a_row_only_closes_its_tab(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let (actions, mut commands) = mpsc::channel(8);
        let (shell, cx) = cx.add_window_view(|window, cx| {
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });
        shell.update(cx, |shell, cx| {
            shell.connected = true;
            for tab in ["t1", "t2"] {
                shell.frame.opened(Tab(tab.into()));
            }
            cx.notify();
        });
        cx.run_until_parked();
        let selected = shell.read_with(cx, |shell, _| shell.own_page().unwrap().tab.clone());
        assert_eq!(selected.0, "t1");
        for (cross, closes) in [("close-t1", "t1"), ("close-t2", "t2")] {
            let at = cx.debug_bounds(cross).expect(cross).center();
            // The × of a tab that is not selected shows under the pointer.
            cx.simulate_mouse_move(at, None, gpui::Modifiers::none());
            cx.simulate_click(at, gpui::Modifiers::none());
            cx.run_until_parked();
            assert!(matches!(
                commands.try_recv(),
                Ok(Command::Browser(Action::Tab(TabCommand::Close(tab)))) if tab.0 == closes
            ));
            assert!(
                commands.try_recv().is_err(),
                "{cross} sends more than Close"
            );
        }
        let beside =
            cx.debug_bounds("close-t2").unwrap().origin - gpui::point(gpui::px(4.), gpui::px(0.));
        cx.simulate_click(beside, gpui::Modifiers::none());
        cx.run_until_parked();
        assert!(matches!(
            commands.try_recv(),
            Ok(Command::Browser(Action::Tab(TabCommand::Select(tab)))) if tab.0 == "t2"
        ));
    }

    #[gpui::test]
    fn a_tab_gone_when_its_row_event_arrives_is_ignored(cx: &mut gpui::TestAppContext) {
        use crate::ui::tabs::{TabAction, TabKind, TabTarget, TabsEvent};

        cx.update(gpui_component::init);
        let (actions, mut commands) = mpsc::channel(8);
        let (shell, cx) = cx.add_window_view(|window, cx| {
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });
        shell.update(cx, |shell, cx| {
            shell.connected = true;
            let target = TabTarget {
                tab: Tab("gone".into()),
                kind: TabKind::Window,
            };
            shell.frame.opened(target.tab.clone());
            shell.sidebar.tabs.update(cx, |_, cx| {
                cx.emit(TabsEvent::Tab(target.clone(), TabAction::Select));
                cx.emit(TabsEvent::Tab(
                    target,
                    TabAction::Close(gpui::ClickEvent::default()),
                ));
            });
            shell
                .frame
                .apply(&clast_browser_sdk::Event::TabClosed { tab: "gone".into() });
        });
        cx.run_until_parked();
        assert!(commands.try_recv().is_err());
    }
}
