//! The settings in the Mac's window: the sidebar lists the shared view's
//! sections in place of the tabs, and the page area shows the one on show.
//! What only macOS keeps is here.

use std::path::PathBuf;

use clast_browser_cursor::Settings as CursorSettings;
use clast_browser_sdk::settings::Setting;
use gpui::{
    AnyElement, Context, Entity, SharedString, Subscription, Task, Window, div, prelude::*, px,
};
use gpui_component::{
    Disableable as _, Selectable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
};
use gpui_kit_assets::IconName;
use objc2::{class, msg_send, rc::Retained, runtime::AnyObject};

use super::login::{self, LoginItem};
use super::sidebar_hint::{Place, hinted};
use super::{Command, Shell, sidebar, theme};
use crate::INTERFACE_SIZES;
use crate::agents::{Action, Agent, Report};
use crate::login::AtLogin;
use crate::settings::{self as model, Section};
use crate::settings_search::{Entry, Target};
use crate::ui::settings::{
    CONTROL_WIDTH, Offer, Own, POLL, Restart, SIZE, SettingsEvent, SettingsView, card, problem,
    set_interface_size, setting_row,
};

mod import;
mod passwords;
mod updates;
pub(super) use import::ImportProgress;
pub(super) use updates::app_updates;

/// The shared view and the sections only this window has.
pub(super) struct SettingsUi {
    pub(super) view: Entity<SettingsView>,
    /// Start at login, as the system last reported it.
    login: LoginItem,
    import: Option<import::ImportUi>,
    passwords: Option<passwords::PasswordsUi>,
    _subscriptions: Vec<Subscription>,
    _poll: Task<()>,
}

impl SettingsUi {
    fn mark_row(&self, target: Target, row: AnyElement, cx: &gpui::App) -> AnyElement {
        self.view.read(cx).mark_row(target, row)
    }

    fn error(&self, id: &str, cx: &gpui::App) -> Option<String> {
        self.view.read(cx).error(id).cloned()
    }
}

/// The Start at login setting's id and error key.
const LOGIN: &str = "start-at-login";

/// The settings the Mac app has: all of them.
const OFFER: Offer = Offer {
    sections: &Section::ALL,
    without: &[],
    engines: &["automatic", "webkit", "chromium"],
    describe: |section| match section {
        Section::Profile => model::profile_description(super::profile::available()),
        _ => section.description(),
    },
    size_hint: Some(model::SIZE_HINT),
    restarts: true,
    reduce_motion,
};

pub(super) fn reduce_motion() -> bool {
    // SAFETY: Read the same AppKit preference as the live overlay on the UI thread.
    unsafe {
        let workspace: Retained<AnyObject> = msg_send![class!(NSWorkspace), sharedWorkspace];
        msg_send![&*workspace, accessibilityDisplayShouldReduceMotion]
    }
}

impl Shell {
    pub(super) fn settings_open(&self) -> bool {
        self.settings.is_some()
    }

    /// Opens the settings view, or keeps it open, as Settings… does.
    /// Returns whether it is open.
    pub fn show_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if !self.settings_open() {
            self.toggle_settings(window, cx);
        }
        self.settings_open()
    }

    pub(super) fn jump_to_setting(
        &mut self,
        entry: &Entry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.show_settings(window, cx) {
            return;
        }
        if let Some(ui) = &self.settings {
            ui.view.update(cx, |view, cx| view.jump(entry, window, cx));
        }
    }

    pub(super) fn clear_settings_mark(&mut self, cx: &mut Context<Self>) {
        if let Some(ui) = &self.settings {
            ui.view.update(cx, |view, cx| view.clear_mark(cx));
        }
    }

    /// The marked setting, for the native shell checks.
    #[doc(hidden)]
    pub fn marked_setting(&self, cx: &gpui::App) -> Option<(Section, Target)> {
        self.settings.as_ref()?.view.read(cx).marked()
    }

    pub(super) fn toggle_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings.take().is_some() {
            self.try_failed_servers(cx);
            cx.notify();
            return;
        }
        self.stop_watching(cx);
        self.usage.open = false;
        self.history = None;
        let Some(state_dir) = self.preferences.clone() else {
            self.error = Some("Settings need the browser service's state directory.".into());
            cx.notify();
            return;
        };
        self.reset_address_edit(cx);
        self.take_keys(window, cx);
        self.settings = Some(self.settings_ui(state_dir, window, cx));
        // The service's own values show which file values wait for a restart.
        self.send(Command::Settings, cx);
        if let Some(ui) = &self.settings {
            ui.view.update(cx, |view, cx| view.read_agents(cx));
        }
        cx.notify();
    }

    /// Restart browser: stops the service, sparing only this window's own
    /// workspace, and connects again with the same tabs.
    pub(super) fn restart_browser(&mut self, cx: &mut Context<Self>) {
        let Some(ui) = &self.settings else {
            return;
        };
        if ui.view.read(cx).restart == Restart::Running {
            return;
        }
        if self.send(Command::Restart, cx) {
            // Nothing else is sent until the window is ready again.
            self.restarting = true;
            self.show_restart(Restart::Running, cx);
        }
        cx.notify();
    }

    pub(super) fn show_restart(&mut self, restart: Restart, cx: &mut Context<Self>) {
        if let Some(ui) = &self.settings {
            ui.view.update(cx, |view, _| view.restart = restart);
        }
    }

    pub(super) fn restart_refused(&mut self, message: String, cx: &mut Context<Self>) {
        self.restarting = false;
        self.show_restart(Restart::Refused(message), cx);
    }

    /// After a connection is ready: an open view reads the new service's
    /// values, so settings that waited for the restart stop saying so.
    pub(super) fn reconnected(&mut self, cx: &mut Context<Self>) {
        self.restarting = false;
        if self.settings_open() {
            self.show_restart(Restart::Idle, cx);
            self.send(Command::Settings, cx);
        }
    }

    pub(super) fn show_running_settings(
        &mut self,
        running: Option<Vec<Setting>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(ui) = &self.settings {
            ui.view
                .update(cx, |view, cx| view.show_running(running, window, cx));
        }
    }

    fn settings_ui(
        &mut self,
        state_dir: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> SettingsUi {
        let focus = self.focus.clone();
        let agents_env = self.agents_env.clone();
        let view = cx.new(|cx| {
            let mut view = SettingsView::new(state_dir, OFFER, focus, window, cx);
            view.agents_env = agents_env;
            view
        });
        let subscriptions = vec![
            cx.observe(&view, |_, _, cx| cx.notify()),
            cx.subscribe_in(&view, window, |shell, _, event, window, cx| {
                shell.settings_event(*event, window, cx);
            }),
        ];
        let poll = cx.spawn(async move |shell, cx| {
            loop {
                cx.background_executor().timer(POLL).await;
                let open = shell.update(cx, |shell, cx| {
                    let Some(ui) = &mut shell.settings else {
                        return false;
                    };
                    // System Settings can turn the login item off or on.
                    if ui.view.read(cx).section() == Section::Service {
                        let login = login::status();
                        if login != ui.login {
                            ui.login = login;
                            cx.notify();
                        }
                    }
                    true
                });
                if !matches!(open, Ok(true)) {
                    break;
                }
            }
        });
        SettingsUi {
            view,
            login: login::status(),
            import: None,
            passwords: None,
            _subscriptions: subscriptions,
            _poll: poll,
        }
    }

    fn settings_event(
        &mut self,
        event: SettingsEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            SettingsEvent::Opened(section) => {
                let Some(ui) = &mut self.settings else {
                    return;
                };
                if section != Section::Passwords {
                    // Shown passwords stay only while their section is open.
                    ui.passwords = None;
                }
                match section {
                    Section::Import => self.prepare_cookie_import(window, cx),
                    Section::Passwords => self.prepare_passwords(),
                    _ => {}
                }
                cx.notify();
            }
            SettingsEvent::Saved => {
                self.send(Command::Settings, cx);
            }
            SettingsEvent::Restart => self.restart_browser(cx),
        }
    }

    /// Shows the Agent cursor section and moves the open view's slider for
    /// `group.name` by `delta`, as an arrow key on the focused slider does.
    /// Returns whether the view has that slider. For the native shell
    /// checks.
    #[doc(hidden)]
    pub fn step_cursor_slider(
        &mut self,
        knob: &str,
        delta: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.select_settings_section(Section::AgentCursor, cx);
        self.settings.as_ref().is_some_and(|ui| {
            ui.view.update(cx, |view, cx| {
                view.step_cursor_slider(knob, delta, window, cx)
            })
        })
    }

    /// What sample page `index` of the cursor preview last drew: the
    /// settings, the cursor's place and, while it plays, its round's time.
    #[doc(hidden)]
    pub fn cursor_preview_frame(
        &self,
        index: usize,
        cx: &gpui::App,
    ) -> Option<(CursorSettings, Option<[f32; 2]>, Option<f64>)> {
        let view = self.settings.as_ref()?.view.read(cx);
        view.cursor_preview_frame(index, cx)
    }

    pub(super) fn set_interface_size(&mut self, percent: u32, cx: &mut Context<Self>) {
        let Some(dir) = &self.preferences else {
            theme::set_interface_size(percent, cx);
            return;
        };
        let result = set_interface_size(dir, percent, cx);
        // The row says why when it shows; the window does otherwise.
        let shows_row = self.settings.as_ref().is_some_and(|ui| {
            ui.view.update(cx, |view, cx| {
                let shows = view.shows(Section::Appearance, cx);
                if shows || result.is_ok() {
                    view.show_result(SIZE, result.clone());
                }
                shows
            })
        });
        if let Err(error) = result
            && !shows_row
        {
            self.error = Some(error);
        }
        cx.notify();
    }

    #[cfg(test)]
    pub(super) fn interface_size_error(&self, cx: &gpui::App) -> Option<String> {
        let view = self.settings.as_ref()?.view.read(cx);
        view.error(SIZE).cloned()
    }

    /// The next offered size above (`larger`) or below the current one.
    pub(super) fn step_interface_size(&mut self, larger: bool, cx: &mut Context<Self>) {
        let now = theme::interface_size();
        let next = if larger {
            INTERFACE_SIZES.into_iter().find(|size| *size > now)
        } else {
            INTERFACE_SIZES.into_iter().rev().find(|size| *size < now)
        };
        if let Some(next) = next {
            self.set_interface_size(next, cx);
        }
    }

    fn set_login(&mut self, choice: AtLogin, cx: &mut Context<Self>) {
        let Some(ui) = &mut self.settings else {
            return;
        };
        let set = login::set(choice);
        ui.view.update(cx, |view, _| view.show_result(LOGIN, set));
        ui.login = login::status();
        cx.notify();
    }

    /// Shows the Agents section. For the native shell checks.
    #[doc(hidden)]
    pub fn show_agent_apps(&mut self, cx: &mut Context<Self>) {
        self.select_settings_section(Section::Agents, cx);
    }

    /// The agents' states once read, and no change is running. For the
    /// native shell checks.
    #[doc(hidden)]
    pub fn agent_reports(&self, cx: &gpui::App) -> Option<Vec<Report>> {
        Some(self.agents.read(cx).reports()?.to_vec())
    }

    /// The app's first window updates the agents an older build connected.
    pub(super) fn update_agents_at_start(&mut self, cx: &mut Context<Self>) {
        let (dir, env) = (self.preferences.as_deref(), self.agents_env.clone());
        self.agents
            .clone()
            .update(cx, |apps, cx| apps.start(dir, env, cx));
    }

    /// Runs `action` on `agent` as its button does. For the native shell
    /// checks.
    #[doc(hidden)]
    pub fn change_agent(&mut self, agent: Agent, action: Action, cx: &mut Context<Self>) {
        if let Some(ui) = &self.settings {
            ui.view
                .update(cx, |view, cx| view.change_agent(agent, action, cx));
        }
    }

    /// Shows `section`. Also used by the native checks.
    #[doc(hidden)]
    pub fn select_settings_section(&mut self, section: Section, cx: &mut Context<Self>) {
        if let Some(ui) = &self.settings {
            ui.view.update(cx, |view, cx| view.open(section, cx));
        }
    }

    /// The sidebar's section list while the view is open.
    pub(super) fn settings_nav(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let collapsed = self.sidebar_collapsed;
        let view = &self.settings.as_ref()?.view;
        Some(view.update(cx, |view, cx| view.nav(collapsed, cx).into_any_element()))
    }

    fn footer_button(&self, id: &'static str, label: &'static str) -> Button {
        Button::new(id)
            .ghost()
            .w_full()
            .h(theme::ui(32.))
            .rounded(theme::RADIUS_SM)
            .accessibility_label(label)
            .when(!self.sidebar_collapsed, |button| {
                button.justify_start().label(label)
            })
    }

    pub(super) fn settings_entry(&self, cx: &mut Context<Self>) -> AnyElement {
        let open = self.settings_open();
        let label = if open { "Back to tabs" } else { "Settings" };
        let button = self
            .footer_button("settings", label)
            .icon(if open {
                IconName::ArrowLeft
            } else {
                IconName::Settings
            })
            .on_click(cx.listener(|shell, _, window, cx| shell.toggle_settings(window, cx)));
        let hint = if open {
            "Back to tabs (⌘,)"
        } else {
            "Settings (⌘,)"
        };
        let place = Place::Sidebar(self.sidebar_width());
        let button = hinted("settings-hint", hint, place, button)
            .debug_selector(|| "settings-entry".to_owned());
        div()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .gap(theme::ui(4.))
            .px(theme::ui(6.))
            .py(theme::ui(2.))
            .border_t_1()
            .border_color(theme::LINE)
            .children(self.update_button(cx))
            .child(button)
            .into_any_element()
    }

    /// The header strip in place of the address bar.
    pub(super) fn settings_header(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let view = self.settings.as_ref().map(|ui| ui.view.read(cx));
        let section = view.map_or("", |view| view.section().label());
        let search = view.map(|view| view.search_field());
        self.window_drag_area("settings-toolbar", cx)
            .h(theme::ui(sidebar::TOOLBAR_HEIGHT))
            .flex()
            .items_center()
            .gap(theme::ui(8.))
            .pl(px(10.
                + (sidebar::TRAFFIC_LIGHTS_END - self.sidebar_width())
                    .max(0.)))
            .pr(theme::ui(12.))
            .border_b_1()
            .border_color(theme::LINE)
            .child(self.sidebar_button(cx))
            .child(div().text_color(theme::FG_3).child("Settings"))
            .child(div().text_color(theme::FG_3).child("/"))
            .child(section)
            .child(div().flex_1())
            .children(search)
    }

    /// The selected section's controls, over the hidden page.
    pub(super) fn settings_page(&self, height: gpui::Pixels, cx: &mut Context<Self>) -> AnyElement {
        let Some(ui) = &self.settings else {
            return div().into_any_element();
        };
        let own = if ui.view.read(cx).searching(cx) {
            Own::default()
        } else {
            self.own_settings(ui, cx)
        };
        let ready = self.can_act();
        ui.view.update(cx, |view, cx| {
            view.ready = ready;
            view.page(own, height, cx)
        })
    }

    /// What only this window has in the section on show.
    fn own_settings(&self, ui: &SettingsUi, cx: &mut Context<Self>) -> Own {
        let above = |above: AnyElement| Own {
            above: Some(above),
            ..Own::default()
        };
        match ui.view.read(cx).section() {
            Section::Import => above(self.cookie_import_controls(ui, cx)),
            Section::Updates => above(self.updates_controls(cx)),
            Section::Passwords => above(self.passwords_controls(ui, cx)),
            Section::Service => Own {
                row: Some(self.login_row(ui, cx)),
                ..Own::default()
            },
            _ => Own::default(),
        }
    }

    fn login_row(&self, ui: &SettingsUi, cx: &mut Context<Self>) -> AnyElement {
        let (chosen, needs_approval) = match ui.login {
            LoginItem::Set {
                choice,
                needs_approval,
            } => (Some(choice), needs_approval),
            LoginItem::Unavailable => (None, false),
        };
        let choices = AtLogin::ALL.into_iter().map(|choice| {
            Button::new(SharedString::from(format!("{LOGIN}-{choice:?}")))
                .small()
                .label(choice.label())
                .accessibility_label(format!("{}: {}", model::LOGIN_LABEL, choice.label()))
                .selected(chosen == Some(choice))
                .toggled(chosen == Some(choice))
                .disabled(chosen.is_none())
                .on_click(cx.listener(move |shell, _, _, cx| shell.set_login(choice, cx)))
        });
        let control = div().flex().flex_wrap().gap_1().children(choices);
        let hint = chosen.map_or("Available when you run Clast Browser.app", AtLogin::hint);
        let pending = needs_approval
            .then(|| "Allow Clast Browser in System Settings → General → Login Items".to_owned());
        ui.mark_row(
            Target::Login,
            setting_row(
                model::LOGIN_LABEL,
                Some(hint.to_owned()),
                pending,
                ui.error(LOGIN, cx),
                control.into_any_element(),
            ),
            cx,
        )
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::Path;

    use clast_browser_sdk::settings as service;
    use gpui::TestAppContext;
    use tokio::sync::mpsc;

    use super::*;
    use crate::agents::{self, Status};
    use crate::ui::settings::agents::{AgentApps, agent_apps, agent_text};

    /// A stand-in `claude` keeping one entry in `STORE`, printing what
    /// `claude mcp get` prints for it.
    const STUB_CLAUDE: &str = r#"#!/bin/sh
s="STORE"
case "$2" in
get) [ -f "$s" ] || { echo "No MCP server named \"$3\"."; exit 1; }
  echo "$3:"; echo "  Type: stdio"; cat "$s";;
remove) rm -f "$s";;
add) shift 2; env=""
  while [ $# -gt 0 ]; do case "$1" in
    -s) shift 2;; -e) env="$env    $2
"; shift 2;; --) shift; break;; *) shift;; esac; done
  cmd=$1; shift
  { echo "  Command: $cmd"; echo "  Args: $*"; echo "  Environment:"; printf %s "$env"; } > "$s";;
esac
"#;

    fn executable(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// #71: the Agents section reads the agents through their CLIs, finds
    /// a stale entry and the linked build, and Fix replaces the entry with
    /// the link and no token.
    #[gpui::test]
    fn agents_section_reports_a_stale_entry_and_fix_replaces_it(cx: &mut TestAppContext) {
        cx.update(gpui_component::init);
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("claude.store");
        executable(
            &dir.path().join("bin/claude"),
            &STUB_CLAUDE.replace("STORE", store.to_str().unwrap()),
        );
        let link = dir.path().join("link").join(agents::SERVER);
        executable(&link, "#!/bin/sh\necho build-native\n");
        std::fs::write(
            &store,
            "  Command: /home/u/.cargo/bin/clast-browser-mcp\n  Args:\n  Environment:\n    CLAST_BROWSER_TOKEN=old\n",
        )
        .unwrap();
        let env = agents::Env {
            path: std::env::join_paths([dir.path().join("bin"), "/usr/bin".into(), "/bin".into()])
                .unwrap(),
            home: dir.path().join("home"),
            link: link.clone(),
            bundled: None,
        };
        let preferences = Some(dir.path().join("state"));
        for made in ["state", "home"] {
            std::fs::create_dir_all(dir.path().join(made)).unwrap();
        }
        let window = cx.add_window(move |window, cx| {
            let (actions, _) = mpsc::channel(8);
            let (_, updates) = mpsc::channel(1);
            let mut shell = Shell::new(window, cx, actions, updates, preferences);
            shell.agents_env = Some(env);
            shell
        });
        let claude = |cx: &mut TestAppContext| {
            window
                .update(cx, |shell, _, cx| {
                    shell
                        .agent_reports(cx)?
                        .into_iter()
                        .find(|report| report.agent == Agent::Claude)
                })
                .unwrap()
        };
        window
            .update(cx, |shell, window, cx| {
                assert!(shell.show_settings(window, cx));
                shell.show_agent_apps(cx);
            })
            .unwrap();
        cx.run_until_parked();
        let report = claude(cx).expect("the agents were read");
        assert!(matches!(report.status, Status::NeedsFix(_)), "{report:?}");
        assert_eq!(report.build.as_deref(), Some("build-native"));
        assert_eq!(report.actions(), [Action::Fix, Action::Remove]);

        window
            .update(cx, |shell, _, cx| {
                shell.change_agent(Agent::Claude, Action::Fix, cx);
            })
            .unwrap();
        cx.run_until_parked();
        let report = claude(cx).expect("Fix finished");
        assert_eq!(report.status, Status::Current, "{report:?}");
        assert_eq!(report.actions(), [Action::Remove]);
        let stored = std::fs::read_to_string(&store).unwrap();
        assert!(stored.contains(link.to_str().unwrap()), "{stored}");
        assert!(!stored.contains("CLAST_BROWSER_TOKEN"), "{stored}");
    }

    /// #403: a start updates an agent an older build connected, unless the
    /// setting is off; a failure shows why until Retry, or a change by the
    /// person, replaces it.
    #[gpui::test]
    fn a_start_updates_connected_agents_and_a_failure_can_be_retried(cx: &mut TestAppContext) {
        const NEW: &str = "0.1.0-nightly.20261202.bbbbbbb";
        cx.update(gpui_component::init);
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name);
        let store = path("claude.store");
        let claude = STUB_CLAUDE.replace("STORE", store.to_str().unwrap());
        executable(&path("bin/claude"), &claude);
        let old = path("old/clast-browser");
        executable(&old, "#!/bin/sh\necho 0.1.0-nightly.20261201.aaaaaaa\n");
        let bundled = path("app/clast-browser");
        executable(&bundled, &format!("#!/bin/sh\necho {NEW}\n"));
        std::fs::write(
            &store,
            format!("  Command: {}\n  Args: mcp\n", old.display()),
        )
        .unwrap();
        for made in ["state", "home"] {
            std::fs::create_dir_all(path(made)).unwrap();
        }
        service::set(&path("state"), "sessions.update_agents", "off").unwrap();
        let env = agents::Env {
            path: std::env::join_paths([path("bin"), "/usr/bin".into(), "/bin".into()]).unwrap(),
            home: path("home"),
            link: path("link/clast-browser"),
            bundled: Some(bundled),
        };
        let preferences = Some(path("state"));
        let window = cx.add_window(move |window, cx| {
            let (actions, _) = mpsc::channel(8);
            let (_, updates) = mpsc::channel(1);
            let mut shell = Shell::new(window, cx, actions, updates, preferences);
            shell.agents_env = Some(env);
            shell
        });
        // Claude's row: its text, then what is wrong.
        let row = |cx: &mut TestAppContext| {
            cx.run_until_parked();
            window
                .update(cx, |shell, _, cx| {
                    let reports = shell.agent_reports(cx).expect("the agents were read");
                    let report = reports.iter().find(|r| r.agent == Agent::Claude).unwrap();
                    agent_text(report, shell.agents.read(cx).outcome(Agent::Claude))
                })
                .unwrap()
        };
        let update = |cx: &mut TestAppContext, f: fn(&mut Shell, &mut Context<Shell>)| {
            window.update(cx, |shell, _, cx| f(shell, cx)).unwrap();
        };

        update(cx, |shell, cx| shell.update_agents_at_start(cx));
        window
            .update(cx, |shell, window, cx| shell.show_settings(window, cx))
            .unwrap();
        let (text, wrong) = row(cx);
        assert!(text.starts_with("Registered, but wrong"), "off: {text}");
        assert!(wrong.unwrap().contains("not the app's link"));

        // The next start, with the setting on; `add` fails.
        service::set(&path("state"), "sessions.update_agents", "on").unwrap();
        let failing = claude.replace("add) ", "add) echo 'disk full' >&2; exit 1; ");
        executable(&path("bin/claude"), &failing);
        cx.update(|cx| {
            let apps = agent_apps(cx);
            apps.update(cx, |apps, _| *apps = AgentApps::default());
        });
        update(cx, |shell, cx| {
            shell.update_agents_at_start(cx);
            shell.show_agent_apps(cx);
        });
        let (_, wrong) = row(cx);
        assert_eq!(wrong.as_deref(), Some("Could not update it: disk full"));

        executable(&path("bin/claude"), &claude);
        update(cx, |shell, cx| {
            let view = shell.settings.as_ref().unwrap().view.clone();
            view.update(cx, |view, cx| view.retry_agent(Agent::Claude, cx));
        });
        assert_eq!(row(cx), (format!("Connected · Updated to {NEW}"), None));

        update(cx, |shell, cx| {
            shell.change_agent(Agent::Claude, Action::Remove, cx)
        });
        let (text, wrong) = row(cx);
        assert!(text.starts_with("Not registered"), "{text}");
        assert_eq!(wrong, None);
    }
}
