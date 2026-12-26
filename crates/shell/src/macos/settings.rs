//! The settings in the Mac's window: the sidebar lists the shared view's
//! sections in place of the tabs, and the page area shows the one on show.
//! The sections only this window has are here: the agent cursor's
//! `agent-cursor.json`, the coding agents, and what macOS keeps.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use clast_browser_cursor::presets::Library;
use clast_browser_cursor::{Knob, Settings as CursorSettings};
use clast_browser_sdk::settings::Setting;
use gpui::{
    AnyElement, Context, Entity, SharedString, Subscription, Task, Window, div, prelude::*, px,
};
use gpui_component::{
    Disableable as _, Selectable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    input::{InputEvent, InputState},
    slider::{Slider, SliderEvent, SliderState},
};
use gpui_kit_assets::IconName;

use super::login::{self, LoginItem};
use super::sidebar_hint::{Place, hinted};
use super::{Command, Shell, sidebar, theme};
use crate::agents::{self, Action, Agent, Report, Status};
use crate::login::AtLogin;
use crate::settings::{self as model, CURSOR_GROUPS, Section};
use crate::settings_search::{Entry, Target};
use crate::ui::settings::{
    CONTROL_WIDTH, Offer, Own, POLL, Restart, SettingsEvent, SettingsView, card, modified,
    page_width, problem, setting_row, show, text_field,
};
use crate::{INTERFACE_SIZES, save_interface_size};

mod agent_updates;
mod import;
mod passwords;
mod preview;
mod updates;
pub(super) use agent_updates::{AgentUpdates, agent_updates};
pub(super) use import::ImportProgress;
pub(super) use preview::reduced as reduce_motion;
pub(super) use updates::app_updates;

/// The least window height at which the cursor preview stays in view.
const PINNED_PREVIEW: f32 = 600.;

/// The shared view and the sections only this window has.
pub(super) struct SettingsUi {
    state_dir: PathBuf,
    pub(super) view: Entity<SettingsView>,
    cursor: Result<CursorSettings, String>,
    presets: Library,
    /// Set when the presets file was unreadable and was kept aside.
    preset_notice: Option<String>,
    /// The cursor values before the last preset was used or the defaults
    /// came back; kept while this view is open.
    undo: Option<model::Undo>,
    preset_name: Entity<InputState>,
    preview: Entity<preview::Preview>,
    advanced: bool,
    sliders: Vec<(&'static Knob, Entity<SliderState>)>,
    tint: Entity<InputState>,
    /// The cursor files' modification times when last read.
    read: [Option<SystemTime>; 2],
    /// Start at login, as the system last reported it.
    login: LoginItem,
    agents: AgentApps,
    import: Option<import::ImportUi>,
    passwords: Option<passwords::PasswordsUi>,
    _subscriptions: Vec<Subscription>,
    _poll: Task<()>,
}

/// The coding agents' MCP entries, as their CLIs last reported.
#[derive(Default)]
struct AgentApps {
    /// `None` until the first read finishes.
    reports: Option<Vec<Report>>,
    /// A CLI call is running; the buttons wait for it.
    busy: bool,
    /// The last change's failure.
    error: Option<String>,
}

impl SettingsUi {
    fn mark_row(&self, target: Target, row: AnyElement, cx: &gpui::App) -> AnyElement {
        self.view.read(cx).mark_row(target, row)
    }

    fn error(&self, id: &str, cx: &gpui::App) -> Option<String> {
        self.view.read(cx).error(id).cloned()
    }

    fn stamps(&self) -> [Option<SystemTime>; 2] {
        [
            modified(&model::cursor_path(&self.state_dir)),
            modified(&model::presets_path(&self.state_dir)),
        ]
    }

    /// Reads the cursor's files again and shows their values in every
    /// control without unsaved typing.
    fn reload(&mut self, window: &mut Window, cx: &mut Context<Shell>) {
        self.read = self.stamps();
        self.cursor = model::cursor_settings(&self.state_dir);
        let (presets, notice) = model::cursor_presets(&self.state_dir);
        self.presets = presets;
        self.preset_notice = notice.or(self.preset_notice.take());
        let cursor = self.cursor.clone().unwrap_or_default();
        if !self.view.read(cx).is_typed(TINT) {
            show(&self.tint, &cursor.colour.tint.to_string(), window, cx);
        }
        let mut changed = None;
        for (knob, slider) in &self.sliders {
            let value = cursor.get(knob);
            if knob.group == "motion" && slider.read(cx).value().start() != value {
                changed.get_or_insert(knob.name);
            }
            slider.update(cx, |slider, cx| slider.set_value(value, window, cx));
        }
        // A reset, a preset or an edited file shows on the pages as a moved
        // slider does. `set_value` emits no `Change`.
        if let Some(name) = changed {
            self.preview.update(cx, |preview, _| {
                if preview.drawn(0).is_some() {
                    preview.show(name, &cursor);
                }
            });
        }
    }
}

const TINT: &str = "colour.tint";
/// The presets card's error key.
const PRESETS: &str = "presets";
/// The Start at login setting's id and error key.
const LOGIN: &str = "start-at-login";
/// The Interface size buttons' id.
const SIZE: &str = "interface-size";

/// The settings the Mac app has: all of them.
const OFFER: Offer = Offer {
    sections: &Section::ALL,
    without: &[],
    engines: &["automatic", "webkit", "chromium"],
    describe: |section| match section {
        Section::Profile => model::profile_description(super::profile::available()),
        _ => section.description(),
    },
    restarts: true,
};

fn knob_id(knob: &Knob) -> String {
    format!("{}.{}", knob.group, knob.name)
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
        self.settings = Some(self.settings_ui(state_dir, window, cx));
        // The service's own values show which file values wait for a restart.
        self.send(Command::Settings, cx);
        self.agent_apps(None, cx);
        cx.notify();
    }

    /// Reads every agent's state, after first running `change` (an agent
    /// and what to do to its entry). The agents' CLIs run on the background
    /// executor, never on the UI thread.
    fn agent_apps(&mut self, change: Option<(Agent, Action)>, cx: &mut Context<Self>) {
        let Some(ui) = &mut self.settings else {
            return;
        };
        // Once an update finishes, the window reads the agents again.
        if ui.agents.busy || self.agent_updates.read(cx).running() {
            return;
        }
        ui.agents.busy = true;
        ui.agents.error = None;
        let env = self.agents_env.clone();
        cx.spawn(async move |shell, cx| {
            let (error, reports) = cx
                .background_executor()
                .spawn(async move {
                    let Some(env) = env.or_else(agents::Env::from_process) else {
                        return (Some("HOME is not set".to_owned()), Vec::new());
                    };
                    let error = change.and_then(|(agent, action)| {
                        agents::act(agent, action, &env)
                            .err()
                            .map(|e| format!("{} {}: {e}", action.label(), agent.label()))
                    });
                    (error, Agent::ALL.map(|a| agents::report(a, &env)).to_vec())
                })
                .await;
            let _ = shell.update(cx, |shell, cx| {
                if let (Some((agent, _)), None) = (change, &error) {
                    shell.agent_updates.update(cx, |u, _| u.forget(agent));
                }
                if let Some(ui) = &mut shell.settings {
                    ui.agents = AgentApps {
                        reports: Some(reports),
                        busy: false,
                        error,
                    };
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Shows what an update of the agents changed.
    pub(super) fn agents_updated(&mut self, cx: &mut Context<Self>) {
        if !self.agent_updates.read(cx).running() {
            self.agent_apps(None, cx);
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
        let view = cx.new(|cx| SettingsView::new(state_dir.clone(), OFFER, focus, window, cx));
        let mut subscriptions = vec![
            cx.observe(&view, |_, _, cx| cx.notify()),
            cx.subscribe_in(&view, window, |shell, _, event, window, cx| {
                shell.settings_event(*event, window, cx);
            }),
        ];
        let tint = cx.new(|cx| InputState::new(window, cx).placeholder("#8ccaff"));
        subscriptions.push(
            cx.subscribe_in(&tint, window, |shell, input, event, window, cx| {
                let Some(ui) = &shell.settings else {
                    return;
                };
                if ui.view.update(cx, |view, _| view.saves(TINT, event)) {
                    let text = input.read(cx).value();
                    shell.edit_settings(TINT, window, cx, |dir| model::set_tint(dir, &text));
                } else if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            }),
        );
        let preset_name = cx.new(|cx| InputState::new(window, cx).placeholder("Preset name"));
        subscriptions.push(
            cx.subscribe_in(&preset_name, window, |shell, _, event, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    shell.save_preset(window, cx);
                }
            }),
        );
        let sliders = CursorSettings::knobs()
            .map(|knob| {
                let step = ((knob.max - knob.min) / 200.).max(0.001);
                let slider = cx.new(|_| {
                    SliderState::new()
                        .min(knob.min)
                        .max(knob.max)
                        .step(step)
                        .default_value(knob.default)
                });
                subscriptions.push(cx.subscribe_in(
                    &slider,
                    window,
                    move |shell, _, event: &SliderEvent, window, cx| match event {
                        SliderEvent::Release(value) => {
                            let value = value.start();
                            shell.edit_settings(&knob_id(knob), window, cx, |dir| {
                                model::set_knob(dir, knob, Some(value))
                            });
                        }
                        // The value label follows the thumb.
                        SliderEvent::Change(_) => {
                            if let Some(ui) = &shell.settings {
                                let saved = ui.cursor.clone().unwrap_or_default();
                                let settings = preview::shown(ui, saved, cx);
                                ui.preview
                                    .update(cx, |preview, _| preview.show(knob.name, &settings));
                            }
                            cx.notify();
                        }
                    },
                ));
                (knob, slider)
            })
            .collect();
        let poll = cx.spawn_in(window, async move |shell, cx| {
            loop {
                cx.background_executor().timer(POLL).await;
                let open = shell.update_in(cx, |shell, window, cx| {
                    let Some(ui) = &mut shell.settings else {
                        return false;
                    };
                    // System Settings can turn the login item off or on.
                    let view = ui.view.read(cx);
                    let (section, searching) = (view.section(), view.searching(cx));
                    if section == Section::Service {
                        let login = login::status();
                        if login != ui.login {
                            ui.login = login;
                            cx.notify();
                        }
                    }
                    if section == Section::AgentCursor
                        && !searching
                        && ui.preview.update(cx, |preview, _| {
                            preview.refresh_motion() || (window.is_visible() && preview.stalled())
                        })
                    {
                        cx.notify();
                    }
                    if ui.stamps() != ui.read {
                        // Unsaved typing, and any refusal of it, stay: the
                        // reload shows the file only in untouched fields.
                        ui.reload(window, cx);
                        cx.notify();
                    }
                    true
                });
                if !matches!(open, Ok(true)) {
                    break;
                }
            }
        });
        let preview = cx.new(|cx| preview::Preview::new(window, cx));
        subscriptions.push(cx.observe(&preview, |_, _, cx| cx.notify()));
        let mut ui = SettingsUi {
            view,
            preview,
            advanced: false,
            state_dir,
            cursor: Ok(CursorSettings::default()),
            presets: Library::default(),
            preset_notice: None,
            undo: None,
            preset_name,
            sliders,
            tint,
            read: [None; 2],
            login: login::status(),
            agents: AgentApps::default(),
            import: None,
            passwords: None,
            _subscriptions: subscriptions,
            _poll: poll,
        };
        ui.reload(window, cx);
        ui
    }

    fn settings_event(
        &mut self,
        event: SettingsEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            SettingsEvent::Opened(section, target) => {
                let Some(ui) = &mut self.settings else {
                    return;
                };
                if let Some(Target::Knob(_, name)) = target
                    && !matches!(name, "size_px" | "glide_speed")
                {
                    ui.advanced = true;
                }
                if section != Section::Passwords {
                    // Shown passwords stay only while their section is open.
                    ui.passwords = None;
                }
                match section {
                    Section::Import => self.prepare_cookie_import(window, cx),
                    Section::Passwords => self.prepare_passwords(),
                    Section::Agents => self.agent_apps(None, cx),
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

    /// Runs one write and shows its result: the files' new values, or the
    /// refusal next to the control. Returns whether it was written.
    fn edit_settings(
        &mut self,
        id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
        write: impl FnOnce(&Path) -> Result<(), String>,
    ) -> bool {
        let Some(ui) = &mut self.settings else {
            return false;
        };
        let view = ui.view.clone();
        let saved = view.update(cx, |view, cx| view.edit(id, window, cx, write));
        if saved {
            if id == PRESETS {
                ui.preset_notice = None;
            }
            ui.reload(window, cx);
        }
        cx.notify();
        saved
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
        let Some(slider) = self.settings.as_ref().and_then(|ui| {
            ui.sliders
                .iter()
                .find(|(k, _)| format!("{}.{}", k.group, k.name) == knob)
                .map(|(_, slider)| slider.clone())
        }) else {
            return false;
        };
        slider.update(cx, |slider, cx| slider.step_thumb(false, delta, window, cx));
        true
    }

    /// What sample page `index` of the cursor preview last drew: the
    /// settings, the cursor's place and, while it plays, its round's time.
    #[doc(hidden)]
    pub fn cursor_preview_frame(
        &self,
        index: usize,
        cx: &gpui::App,
    ) -> Option<(CursorSettings, Option<[f32; 2]>, Option<f64>)> {
        self.settings.as_ref()?.preview.read(cx).drawn(index)
    }

    pub(super) fn set_interface_size(&mut self, percent: u32, cx: &mut Context<Self>) {
        theme::set_interface_size(percent, cx);
        let Some(dir) = &self.preferences else {
            return;
        };
        if let Err(error) = save_interface_size(dir, percent) {
            self.error = Some(format!("Could not save the interface size: {error}"));
        }
        cx.notify();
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
    pub fn agent_reports(&self) -> Option<Vec<Report>> {
        let apps = &self.settings.as_ref()?.agents;
        apps.reports.clone().filter(|_| !apps.busy)
    }

    /// Runs `action` on `agent` as its button does. For the native shell
    /// checks.
    #[doc(hidden)]
    pub fn change_agent(&mut self, agent: Agent, action: Action, cx: &mut Context<Self>) {
        self.agent_apps(Some((agent, action)), cx);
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
        let button = hinted("settings-hint", hint, place, button);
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
            self.own_settings(ui, height, cx)
        };
        let ready = self.can_act();
        ui.view.update(cx, |view, cx| {
            view.ready = ready;
            view.page(own, cx)
        })
    }

    /// What only this window has in the section on show.
    fn own_settings(&self, ui: &SettingsUi, height: gpui::Pixels, cx: &mut Context<Self>) -> Own {
        let above = |above: AnyElement| Own {
            above: Some(above),
            ..Own::default()
        };
        match ui.view.read(cx).section() {
            Section::Appearance => above(card().child(Self::size_row(ui, cx)).into_any_element()),
            Section::Import => above(self.cookie_import_controls(ui, cx)),
            Section::Updates => above(self.updates_controls(cx)),
            Section::Passwords => above(self.passwords_controls(ui, cx)),
            Section::Agents => above(self.agent_apps_card(ui, cx)),
            Section::Service => Own {
                row: Some(self.login_row(ui, cx)),
                ..Own::default()
            },
            Section::AgentCursor => self.cursor_section(ui, height, cx),
            _ => Own::default(),
        }
    }

    fn cursor_section(&self, ui: &SettingsUi, height: gpui::Pixels, cx: &mut Context<Self>) -> Own {
        let controls = self.cursor_controls(ui, cx);
        let Ok(cursor) = ui.cursor else {
            return Own {
                above: Some(controls),
                ..Own::default()
            };
        };
        // The cursor preview stays in view above its settings when that
        // leaves them enough room.
        if height >= theme::ui(PINNED_PREVIEW) {
            let pinned = div()
                .flex_shrink_0()
                .max_w(page_width())
                .flex()
                .flex_col()
                .gap(theme::ui(10.))
                .px(theme::ui(28.))
                .pt(theme::ui(16.))
                .pb(theme::ui(4.))
                .child(Self::cursor_heading(ui, cx))
                .child(preview::panel(ui, cursor, cx));
            return Own {
                above: Some(controls),
                pinned: Some(pinned.into_any_element()),
                ..Own::default()
            };
        }
        let preview = div()
            .flex()
            .flex_col()
            .gap(theme::ui(10.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(preview::play_button(ui, cx))
                    .child(preview::hint(ui, cx)),
            )
            .child(preview::panel(ui, cursor, cx));
        let section = div().flex().flex_col().gap_4();
        Own {
            above: Some(section.child(preview).child(controls).into_any_element()),
            ..Own::default()
        }
    }

    /// The section's title with the preview's button, in one row.
    fn cursor_heading(ui: &SettingsUi, cx: &mut Context<Self>) -> AnyElement {
        let heading = div()
            .flex()
            .items_center()
            .gap_2()
            .h(theme::ui(28.))
            .child(
                div()
                    .flex_1()
                    .text_lg()
                    .text_color(theme::FG)
                    .child(Section::AgentCursor.label()),
            )
            .child(preview::hint(ui, cx))
            .child(preview::play_button(ui, cx));
        ui.mark_row(Target::Section, heading.into_any_element(), cx)
    }

    fn size_row(ui: &SettingsUi, cx: &mut Context<Self>) -> AnyElement {
        let sizes = INTERFACE_SIZES.into_iter().map(|percent| {
            let chosen = theme::interface_size() == percent;
            let button = Button::new((SIZE, percent as usize))
                .small()
                .label(format!("{percent}%"))
                .accessibility_label(format!("{}: {percent}%", model::SIZE_LABEL))
                .selected(chosen)
                .toggled(chosen)
                .on_click(cx.listener(move |shell, _, _, cx| {
                    shell.set_interface_size(percent, cx);
                }));
            div()
                .debug_selector(move || format!("{SIZE}-{percent}"))
                .child(button)
        });
        ui.mark_row(
            Target::InterfaceSize,
            setting_row(
                model::SIZE_LABEL,
                Some(model::SIZE_HINT.to_owned()),
                None,
                None,
                div()
                    .flex()
                    .flex_wrap()
                    .gap_1()
                    .children(sizes)
                    .into_any_element(),
            ),
            cx,
        )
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

    /// One row for each coding agent: its state, and the changes it allows.
    fn agent_apps_card(&self, ui: &SettingsUi, cx: &mut Context<Self>) -> AnyElement {
        let apps = &ui.agents;
        let updates = self.agent_updates.read(cx);
        let busy = apps.busy || updates.running();
        let rows = match &apps.reports {
            Some(reports) => reports
                .iter()
                .map(|report| {
                    let agent = report.agent;
                    let outcome = updates.outcome(agent);
                    let failed = matches!(outcome, Some(Err(_)));
                    let (hint, problems) = agent_text(report, outcome);
                    let retry = failed.then(|| {
                        Button::new(SharedString::from(format!("agent-{agent:?}-Retry")))
                            .small()
                            .primary()
                            .label("Retry")
                            .disabled(busy)
                            .on_click(cx.listener(move |shell, _, _, cx| {
                                shell.update_agents(Some(agent), cx);
                            }))
                    });
                    // Retry does what Connect and Fix would.
                    let actions = report.actions().into_iter();
                    let actions = actions.filter(|&a| !failed || a == Action::Remove);
                    let buttons = actions.map(|action| {
                        let button =
                            Button::new(SharedString::from(format!("agent-{agent:?}-{action:?}")))
                                .small()
                                .label(action.label())
                                .disabled(busy)
                                .on_click(cx.listener(move |shell, _, _, cx| {
                                    shell.agent_apps(Some((agent, action)), cx);
                                }));
                        if action == Action::Remove {
                            button
                        } else {
                            button.primary()
                        }
                    });
                    setting_row(
                        report.agent.label(),
                        Some(hint),
                        None,
                        problems,
                        div()
                            .flex()
                            .gap_2()
                            .children(retry)
                            .children(buttons)
                            .into_any_element(),
                    )
                })
                .collect(),
            None => vec![setting_row(
                "Checking agents…",
                None,
                None,
                None,
                div().into_any_element(),
            )],
        };
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .text_size(theme::ui(theme::TEXT_XS))
                    .text_color(theme::FG_3)
                    .child("AGENT APPS"),
            )
            .child(card().children(rows).children(apps.error.clone().map(|error| {
                div()
                    .px(theme::ui(14.))
                    .py(theme::ui(10.))
                    .text_size(theme::ui(theme::TEXT_XS))
                    .text_color(theme::NEGATIVE)
                    .child(error)
            })))
            .child(
                div()
                    .text_size(theme::ui(theme::TEXT_XS))
                    .text_color(theme::FG_3)
                    .child(
                        "Connect registers this app's clast-browser mcp with the agent through its own CLI and installs the /clast-browser skill.",
                    ),
            )
            .into_any_element()
    }

    fn cursor_controls(&self, ui: &SettingsUi, cx: &mut Context<Self>) -> AnyElement {
        let cursor = match &ui.cursor {
            Ok(cursor) => cursor,
            Err(error) => return problem(error.clone()),
        };
        let mut primary = |name| {
            let (knob, slider) = ui.sliders.iter().find(|(k, _)| k.name == name).unwrap();
            self.knob_row(ui, cursor, knob, slider, cx)
        };
        let size = primary("size_px");
        let motion = primary("glide_speed");
        let tint = ui.mark_row(
            Target::Tint,
            setting_row(
                model::TINT_LABEL,
                Some(model::TINT_HINT.into()),
                None,
                ui.error(TINT, cx),
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .w(theme::ui(CONTROL_WIDTH))
                    .child(text_field(&ui.tint))
                    .child(
                        Button::new("reset-tint")
                            .ghost()
                            .xsmall()
                            .icon(IconName::RotateCcw)
                            .tooltip("Reset tint")
                            .accessibility_label("Reset tint")
                            .on_click(cx.listener(|shell, _, window, cx| {
                                shell.edit_settings(TINT, window, cx, |dir| {
                                    model::set_tint(dir, "")
                                });
                            })),
                    )
                    .into_any_element(),
            ),
            cx,
        );
        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(self.preset_card(ui, cursor, cx))
            .child(card().child(size).child(tint).child(motion))
            .child(
                Button::new("advanced-cursor")
                    .ghost()
                    .small()
                    .icon(if ui.advanced {
                        IconName::ChevronDown
                    } else {
                        IconName::ChevronRight
                    })
                    .label("Advanced")
                    .on_click(cx.listener(|shell, _, _, cx| {
                        if let Some(ui) = &mut shell.settings {
                            ui.advanced = !ui.advanced;
                            cx.notify();
                        }
                    })),
            )
            .children(
                CURSOR_GROUPS
                    .into_iter()
                    .filter(|_| ui.advanced)
                    .map(|(group, heading)| {
                        div()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .child(
                                div()
                                    .text_size(theme::ui(theme::TEXT_XS))
                                    .text_color(theme::FG_3)
                                    .child(heading.to_uppercase()),
                            )
                            .child(
                                card().children(
                                    ui.sliders
                                        .iter()
                                        .filter(|(knob, _)| {
                                            knob.group == group
                                                && !matches!(knob.name, "size_px" | "glide_speed")
                                        })
                                        .map(|(knob, slider)| {
                                            self.knob_row(ui, cursor, knob, slider, cx)
                                        }),
                                ),
                            )
                    }),
            )
            .child(
                div()
                    .text_size(theme::ui(theme::TEXT_XS))
                    .text_color(theme::FG_3)
                    .child(format!(
                        "Saved in {}.",
                        model::cursor_path(&ui.state_dir).display()
                    )),
            )
            .into_any_element()
    }

    /// Runs a presets-file change, and shows the notice when it set a
    /// corrupt file aside.
    fn edit_presets(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        write: impl FnOnce(&Path) -> Result<Option<String>, String>,
    ) -> bool {
        let mut notice = None;
        let saved = self.edit_settings(PRESETS, window, cx, |dir| write(dir).map(|n| notice = n));
        if saved && let Some(ui) = &mut self.settings {
            // Only the change that replaces the values keeps an undo point.
            ui.undo = None;
            if notice.is_some() {
                ui.preset_notice = notice;
            }
            cx.notify();
        }
        saved
    }

    /// Like [`Self::edit_presets`] for a change that replaces the cursor's
    /// values: on success the values from before can be put back.
    fn replace_cursor(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        write: impl FnOnce(&Path) -> Result<Option<String>, String>,
    ) {
        let point = self
            .settings
            .as_ref()
            .and_then(|ui| model::undo_point(&ui.state_dir, &ui.presets));
        if self.edit_presets(window, cx, write)
            && let Some(ui) = &mut self.settings
        {
            ui.undo = point;
        }
    }

    fn save_preset(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ui) = &self.settings else {
            return;
        };
        let name = ui.preset_name.read(cx).value().to_string();
        if self.edit_presets(window, cx, |dir| model::save_preset(dir, &name))
            && let Some(ui) = &self.settings
        {
            show(&ui.preset_name, "", window, cx);
        }
    }

    fn preset_card(
        &self,
        ui: &SettingsUi,
        cursor: &CursorSettings,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let active = ui.presets.active();
        let edited = active
            .as_ref()
            .is_some_and(|e| e.settings.to_value() != cursor.to_value());
        let rows = ui
            .presets
            .entries()
            .into_iter()
            .enumerate()
            .map(|(i, entry)| {
                let is_active = active.as_ref().is_some_and(|a| a.name == entry.name);
                let name = entry.name.clone();
                let button = |id: &'static str, label: &'static str| {
                    Button::new(SharedString::from(format!("preset-{id}-{i}")))
                        .ghost()
                        .xsmall()
                        .label(label)
                        .accessibility_label(format!("{label} {}", entry.name))
                };
                let mut buttons = div().flex().items_center().gap_1().child(
                    button("duplicate", "Duplicate").on_click(cx.listener({
                        let name = name.clone();
                        move |shell, _, window, cx| {
                            shell.edit_presets(window, cx, |dir| {
                                model::duplicate_preset(dir, &name)
                            });
                        }
                    })),
                );
                if !entry.builtin {
                    buttons = buttons.child(button("delete", "Delete").on_click(cx.listener({
                        let name = name.clone();
                        move |shell, _, window, cx| {
                            shell.edit_presets(window, cx, |dir| model::delete_preset(dir, &name));
                        }
                    })));
                }
                let mut label = div().flex().items_center().gap_2().child(
                    div()
                        .when(is_active, |d| d.font_weight(gpui::FontWeight::SEMIBOLD))
                        .child(entry.name.clone()),
                );
                for tag in [
                    entry.builtin.then_some("Built in"),
                    (is_active && !edited).then_some("In use"),
                    (is_active && edited).then_some("In use, edited"),
                ]
                .into_iter()
                .flatten()
                {
                    label = label.child(
                        div()
                            .text_size(theme::ui(theme::TEXT_XS))
                            .text_color(theme::FG_3)
                            .child(tag),
                    );
                }
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_4()
                    .px(theme::ui(14.))
                    .py(theme::ui(6.))
                    .border_b_1()
                    .border_color(theme::LINE)
                    .child(
                        div()
                            .id(SharedString::from(format!("preset-use-{i}")))
                            .role(gpui::Role::Button)
                            .aria_label(format!("Use {}", entry.name))
                            .tab_stop(true)
                            .flex_1()
                            .py(theme::ui(4.))
                            .rounded(theme::RADIUS_SM)
                            .cursor_pointer()
                            .hover(|row| row.bg(theme::SURFACE_2))
                            .focus_visible(|row| row.bg(theme::SURFACE_3))
                            .child(label)
                            .on_click(cx.listener(move |shell, _, window, cx| {
                                shell.replace_cursor(window, cx, |dir| {
                                    model::use_preset(dir, &name)
                                });
                            })),
                    )
                    .child(buttons)
            });
        let custom = active.clone().filter(|e| !e.builtin);
        let can_rename = custom.is_some();
        let rename_label = custom.as_ref().map_or_else(
            || "Rename".to_owned(),
            |e| format!("Rename \u{201c}{}\u{201d}", e.name),
        );
        let controls = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .px(theme::ui(14.))
            .py(theme::ui(10.))
            .child(
                div()
                    .flex_1()
                    .min_w(theme::ui(160.))
                    .child(text_field(&ui.preset_name)),
            )
            .child(
                Button::new("preset-save")
                    .small()
                    .label("Save current as new")
                    .on_click(cx.listener(|shell, _, window, cx| shell.save_preset(window, cx))),
            )
            .child(
                Button::new("preset-rename")
                    .small()
                    .label(rename_label)
                    .disabled(!can_rename)
                    .on_click(cx.listener(|shell, _, window, cx| {
                        let Some(ui) = &shell.settings else {
                            return;
                        };
                        let to = ui.preset_name.read(cx).value().to_string();
                        let Some(from) = ui.presets.active().map(|e| e.name) else {
                            return;
                        };
                        let rename = |dir: &Path| model::rename_preset(dir, &from, &to);
                        if shell.edit_presets(window, cx, rename)
                            && let Some(ui) = &shell.settings
                        {
                            show(&ui.preset_name, "", window, cx);
                        }
                    })),
            )
            .children(custom.filter(|_| edited).map(|entry| {
                let name = entry.name.clone();
                Button::new("preset-update")
                    .small()
                    .label(format!("Update \u{201c}{}\u{201d}", entry.name))
                    .on_click(cx.listener(move |shell, _, window, cx| {
                        shell.edit_presets(window, cx, |dir| model::update_preset(dir, &name));
                    }))
            }))
            .child(
                Button::new("preset-restore")
                    .small()
                    .label("Restore defaults")
                    .on_click(cx.listener(|shell, _, window, cx| {
                        shell.replace_cursor(window, cx, model::restore_cursor_defaults);
                    })),
            )
            .children(ui.undo.clone().map(|undo| {
                Button::new("preset-undo")
                    .small()
                    .label("Undo")
                    .accessibility_label("Undo the last preset or restore")
                    .on_click(cx.listener(move |shell, _, window, cx| {
                        shell.edit_presets(window, cx, |dir| model::undo_cursor(dir, &undo));
                    }))
            }));
        let note = |text: String, color: theme::Oklch| {
            div()
                .px(theme::ui(14.))
                .pb(theme::ui(8.))
                .text_size(theme::ui(theme::TEXT_XS))
                .text_color(color)
                .child(text)
        };
        card()
            .child(
                div()
                    .px(theme::ui(14.))
                    .pt(theme::ui(10.))
                    .pb(theme::ui(4.))
                    .text_size(theme::ui(theme::TEXT_XS))
                    .text_color(theme::FG_3)
                    .child("PRESETS"),
            )
            .children(rows)
            .child(controls)
            .children(
                ui.error(PRESETS, cx)
                    .map(|error| note(error, theme::NEGATIVE)),
            )
            .children(ui.preset_notice.clone().map(|text| note(text, theme::FG_3)))
            .into_any_element()
    }

    fn knob_row(
        &self,
        ui: &SettingsUi,
        cursor: &CursorSettings,
        knob: &'static Knob,
        slider: &Entity<SliderState>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let shown = slider.read(cx).value().start();
        let changed = cursor.get(knob) != knob.default;
        let doc = knob.doc.trim();
        let unit = match knob.name {
            "size_px" => " pt",
            "glide_speed" => " pt/s",
            "light_angle" => "°",
            "refraction" | "bevel" | "frost" | "spec_width" | "shadow_blur" | "shadow_offset"
            | "drift" | "ripple_size" | "ripple_width" => " u",
            "ripple_time" | "glide_min" | "glide_max" | "drag_step" | "dip_in" | "dip_out"
            | "fade_in" | "fade_out" | "outline_hold" | "outline_fade" | "idle_rest"
            | "idle_ease" => " s",
            _ => "",
        };
        let control = div()
            .flex()
            .items_center()
            .gap_2()
            .child(
                div()
                    .w(theme::ui(CONTROL_WIDTH))
                    .child(Slider::new(slider).accessibility_label(model::knob_label(knob))),
            )
            .child(
                div()
                    .w(theme::ui(80.))
                    .text_right()
                    .text_color(theme::FG_2)
                    .child(format!("{shown:.2}{unit}")),
            )
            .child(div().w(theme::ui(22.)).when(changed, |slot| {
                slot.child(
                    Button::new(SharedString::from(format!("reset-{}", knob_id(knob))))
                        .ghost()
                        .xsmall()
                        .icon(IconName::RotateCcw)
                        .tooltip(format!("Reset to {}", knob.default))
                        .accessibility_label(format!("Reset {}", model::knob_label(knob)))
                        .on_click(cx.listener(move |shell, _, window, cx| {
                            shell.edit_settings(&knob_id(knob), window, cx, |dir| {
                                model::set_knob(dir, knob, None)
                            });
                        })),
                )
            }));
        ui.mark_row(
            Target::Knob(knob.group, knob.name),
            setting_row(
                model::knob_label(knob),
                (!doc.is_empty()).then(|| doc.to_owned()),
                None,
                ui.error(&knob_id(knob), cx),
                control.into_any_element(),
            ),
            cx,
        )
    }
}

/// An agent row's status line, with the bundled build, and what is wrong.
/// `outcome` is what the app's last update of it came to.
fn agent_text(
    report: &Report,
    outcome: Option<&Result<String, String>>,
) -> (String, Option<String>) {
    let (status, problems) = match &report.status {
        Status::NotDetected => (
            format!("Not detected: {} is not on PATH", report.agent.label()),
            None,
        ),
        Status::NotRegistered => ("Not registered".to_owned(), None),
        Status::Current => ("Connected".to_owned(), None),
        Status::NeedsFix(problems) => (
            "Registered, but wrong".to_owned(),
            Some(agents::describe(problems)),
        ),
        Status::Unknown(why) => (format!("Could not read its entry: {why}"), None),
    };
    let detected = report.status != Status::NotDetected;
    let mut hint = status;
    match (outcome, &report.build) {
        (Some(Ok(build)), _) if report.status == Status::Current => {
            hint.push_str(&format!(" · Updated to {build}"));
        }
        (_, Some(build)) if detected => hint.push_str(&format!(" · bundled build {build}")),
        _ => {}
    }
    let problems = match outcome {
        Some(Err(why)) => Some(format!("Could not update it: {why}")),
        _ => problems,
    };
    if detected && !report.link_ready {
        hint.push_str(&format!(
            " · {} is missing; install the app with scripts/mac-app.sh --install",
            report.link.display()
        ));
    }
    (hint, problems)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use clast_browser_sdk::settings as service;
    use gpui::TestAppContext;
    use tokio::sync::mpsc;

    use super::*;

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
                .update(cx, |shell, _, _| {
                    shell
                        .agent_reports()?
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
                    let reports = shell.agent_reports().expect("the agents were read");
                    let report = reports.iter().find(|r| r.agent == Agent::Claude).unwrap();
                    agent_text(report, shell.agent_updates.read(cx).outcome(Agent::Claude))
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
            let updates = agent_updates(cx);
            updates.update(cx, |updates, _| *updates = AgentUpdates::default());
        });
        update(cx, |shell, cx| shell.update_agents_at_start(cx));
        let (_, wrong) = row(cx);
        assert_eq!(wrong.as_deref(), Some("Could not update it: disk full"));

        executable(&path("bin/claude"), &claude);
        update(cx, |shell, cx| shell.update_agents(Some(Agent::Claude), cx));
        assert_eq!(row(cx), (format!("Connected · Updated to {NEW}"), None));

        update(cx, |shell, cx| {
            shell.change_agent(Agent::Claude, Action::Remove, cx)
        });
        let (text, wrong) = row(cx);
        assert!(text.starts_with("Not registered"), "{text}");
        assert_eq!(wrong, None);
    }
}
