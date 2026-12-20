//! The settings view: the sidebar lists its sections in place of the tabs,
//! the page area shows one section's controls over `settings.toml` and
//! `agent-cursor.json` (`crate::settings`).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use clast_browser_cursor::presets::Library;
use clast_browser_cursor::{Knob, Settings as CursorSettings};
use clast_browser_sdk::settings::{self as service, Key, Setting};
use gpui::{
    AnyElement, Context, Entity, ScrollAnchor, SharedString, Subscription, Task, Window, div,
    prelude::*, px,
};
use gpui_component::{
    Disableable as _, Icon, Selectable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    input::{Input, InputEvent, InputState},
    slider::{Slider, SliderEvent, SliderState},
    switch::Switch,
    tooltip::Tooltip,
};
use gpui_kit_assets::IconName;

use super::login::{self, LoginItem};
use super::sidebar_hint::{Place, hinted};
use super::{Command, Shell, sidebar, theme};
use crate::address_prefix::{self, Prefix};
use crate::agents::{self, Action, Agent, Report, Status};
use crate::login::AtLogin;
use crate::settings::{self as model, CURSOR_GROUPS, Section, ServiceRow};
use crate::settings_search::{self, Entry, Target};
use crate::{INTERFACE_SIZES, save_interface_size};

mod agent_updates;
mod engines;
mod import;
mod passwords;
mod preview;
mod updates;
pub(super) use agent_updates::{AgentUpdates, agent_updates};
pub(super) use import::ImportProgress;
pub(super) use preview::reduced as reduce_motion;
pub(super) use updates::app_updates;

/// How often an open view looks for hand edits to the files.
const POLL: Duration = Duration::from_secs(1);
const ROW_HEIGHT: f32 = 30.;
const CONTROL_WIDTH: f32 = 180.;
/// The least window height at which the cursor preview stays in view.
const PINNED_PREVIEW: f32 = 600.;

pub(super) struct SettingsUi {
    state_dir: PathBuf,
    pub(super) section: Section,
    search: Entity<InputState>,
    mark: Option<(Target, ScrollAnchor)>,
    /// The running service's settings, once it answered.
    running: Option<Vec<Setting>>,
    rows: Result<Vec<ServiceRow>, String>,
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
    inputs: HashMap<&'static str, Entity<InputState>>,
    engines: engines::EnginesUi,
    sliders: Vec<(&'static Knob, Entity<SliderState>)>,
    tint: Entity<InputState>,
    /// The last refused value's message, by key (`tabs.max_loaded`,
    /// `glass.frost`).
    errors: HashMap<String, String>,
    /// Text fields the person typed in since their value was last saved.
    /// Only these keep their text over the file's, and only these save on
    /// blur, so a field that was merely focused never writes back a value
    /// the file has since moved past.
    typed: HashSet<String>,
    /// The files' modification times when last read.
    read: [Option<SystemTime>; 4],
    pub(super) restart: Restart,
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

/// Where Restart browser stands.
#[derive(Debug, Default, PartialEq)]
pub(super) enum Restart {
    #[default]
    Idle,
    /// Asked; the window connects again once the service is back.
    Running,
    /// The service refused, naming the sessions that keep it running.
    Refused(String),
}

fn modified(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

impl SettingsUi {
    fn mark_row(&self, target: Target, row: impl IntoElement) -> AnyElement {
        if let Some((_, anchor)) = self.mark.as_ref().filter(|(marked, _)| *marked == target) {
            div()
                .id("marked-setting")
                .bg(theme::SURFACE_3)
                .rounded(theme::RADIUS_SM)
                .anchor_scroll(Some(anchor.clone()))
                .child(row)
                .into_any_element()
        } else {
            row.into_any_element()
        }
    }

    fn stamps(&self) -> [Option<SystemTime>; 4] {
        [
            modified(&service::path(&self.state_dir)),
            modified(&model::cursor_path(&self.state_dir)),
            modified(&model::presets_path(&self.state_dir)),
            modified(&crate::search_engines::path(&self.state_dir)),
        ]
    }

    fn row(&self, key: Key) -> Option<&ServiceRow> {
        self.rows.as_ref().ok()?.iter().find(|row| row.key == key)
    }

    /// Reads both files again and shows their values in every control
    /// without unsaved typing.
    fn reload(&mut self, window: &mut Window, cx: &mut Context<Shell>) {
        self.read = self.stamps();
        self.rows = model::service_rows(&self.state_dir, self.running.as_deref());
        self.cursor = model::cursor_settings(&self.state_dir);
        self.engines.list = crate::search_engines::load(&self.state_dir);
        let (presets, notice) = model::cursor_presets(&self.state_dir);
        self.presets = presets;
        self.preset_notice = notice.or(self.preset_notice.take());
        let values: Vec<_> = Key::ALL
            .iter()
            .filter_map(|&key| {
                let value = &self.row(key)?.value;
                // The ports' field adds to the list shown under it.
                let text = if key == Key::PortRange { "" } else { value };
                Some((key.name(), text.to_owned()))
            })
            .collect();
        for (name, value) in values {
            if let Some(input) = self.inputs.get(name)
                && !self.typed.contains(name)
            {
                show(input, &value, window, cx);
            }
        }
        let cursor = self.cursor.clone().unwrap_or_default();
        if !self.typed.contains(TINT) {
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

/// Sets a field's text; `set_value` emits no `Change`, so this does not
/// count as typing.
fn show(input: &Entity<InputState>, value: &str, window: &mut Window, cx: &mut Context<Shell>) {
    input.update(cx, |input, cx| {
        if input.value() != value {
            input.set_value(value.to_owned(), window, cx);
        }
    });
}

/// Whether `event` on the field `id` saves it: Enter always, blur only
/// after typing. Typing marks the field.
fn saves(ui: &mut SettingsUi, id: &str, event: &InputEvent) -> bool {
    match event {
        InputEvent::Change => {
            ui.typed.insert(id.to_owned());
            false
        }
        InputEvent::PressEnter { .. } => true,
        InputEvent::Blur => ui.typed.contains(id),
        InputEvent::Focus => false,
    }
}

/// Never narrower than at 100%, which the cursor's sample pages need.
fn page_width() -> gpui::Pixels {
    theme::ui(640.).max(px(640.))
}

fn section_icon(section: Section) -> IconName {
    match section {
        Section::Tabs => IconName::PanelsTopLeft,
        Section::Appearance => IconName::ALargeSmall,
        Section::Sessions => IconName::Users,
        Section::Agents => IconName::Bot,
        Section::Journal => IconName::ScrollText,
        Section::NewTab => IconName::Network,
        Section::Search => IconName::Search,
        Section::Service => IconName::Server,
        Section::AgentCursor => IconName::MousePointer2,
        Section::Profile => IconName::User,
        Section::Passwords => IconName::KeyRound,
        Section::Import => IconName::Download,
        Section::Updates => IconName::CircleArrowDown,
    }
}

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
        self.open_settings_section(entry.section, window, cx);
        let ui = self.settings.as_mut().unwrap();
        if let Target::Knob(_, name) = entry.target
            && !matches!(name, "size_px" | "glide_speed")
        {
            ui.advanced = true;
        }
        let anchor = ScrollAnchor::for_handle(self.settings_scroll.clone());
        if entry.target != Target::Section {
            let anchor = anchor.clone();
            // Give the new section a layout before the anchor reads its position.
            window.on_next_frame(move |window, cx| {
                anchor.scroll_to(window, cx);
                window.on_next_frame(|window, _| window.refresh());
            });
        }
        ui.mark = Some((entry.target, anchor));
        self.focus.focus(window, cx);
        cx.notify();
    }

    pub(super) fn clear_settings_mark(&mut self, cx: &mut Context<Self>) {
        if let Some(ui) = &mut self.settings
            && ui.mark.take().is_some()
        {
            cx.notify();
        }
    }

    /// The marked setting, for the native shell checks.
    #[doc(hidden)]
    pub fn marked_setting(&self) -> Option<(Section, crate::settings_search::Target)> {
        let ui = self.settings.as_ref()?;
        Some((ui.section, ui.mark.as_ref()?.0))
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
        self.settings_scroll.set_offset(gpui::point(px(0.), px(0.)));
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
        let Some(ui) = &mut self.settings else {
            return;
        };
        if ui.restart == Restart::Running {
            return;
        }
        if self.send(Command::Restart, cx) {
            // Nothing else is sent until the window is ready again.
            self.restarting = true;
            if let Some(ui) = &mut self.settings {
                ui.restart = Restart::Running;
            }
        }
        cx.notify();
    }

    pub(super) fn restart_refused(&mut self, message: String) {
        self.restarting = false;
        if let Some(ui) = &mut self.settings {
            ui.restart = Restart::Refused(message);
        }
    }

    /// After a connection is ready: an open view reads the new service's
    /// values, so settings that waited for the restart stop saying so.
    pub(super) fn reconnected(&mut self, cx: &mut Context<Self>) {
        self.restarting = false;
        if let Some(ui) = &mut self.settings {
            ui.restart = Restart::Idle;
            self.send(Command::Settings, cx);
        }
    }

    pub(super) fn show_running_settings(
        &mut self,
        running: Option<Vec<Setting>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(ui) = &mut self.settings {
            ui.running = running;
            ui.reload(window, cx);
            cx.notify();
        }
    }

    fn settings_ui(
        &mut self,
        state_dir: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> SettingsUi {
        let mut subscriptions = Vec::new();
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search settings"));
        subscriptions.push(
            cx.subscribe_in(
                &search,
                window,
                |shell, input, event, window, cx| match event {
                    InputEvent::Change => {
                        shell
                            .settings_scroll
                            .set_offset(gpui::point(px(0.), px(0.)));
                        cx.notify();
                    }
                    InputEvent::Focus => shell.clear_settings_mark(cx),
                    InputEvent::PressEnter { .. } => {
                        if let Some(hit) = settings_search::find(&input.read(cx).value()).first() {
                            shell.jump_to_setting(hit.entry, window, cx);
                        }
                    }
                    _ => {}
                },
            ),
        );
        let mut inputs = HashMap::new();
        for key in Key::ALL.into_iter().filter(|&key| {
            model::switch_values(key).is_none()
                && !matches!(
                    key,
                    Key::PersonalEngine | Key::AgentEngine | Key::SearchEngine
                )
        }) {
            let placeholder = if key == Key::PortRange {
                "Add a port or range"
            } else {
                key.default_text()
            };
            let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
            subscriptions.push(cx.subscribe_in(
                &input,
                window,
                move |shell, input, event, window, cx| {
                    let Some(ui) = &mut shell.settings else {
                        return;
                    };
                    if saves(ui, key.name(), event) {
                        let text = input.read(cx).value();
                        if key == Key::PortRange {
                            shell.add_ports(&text, window, cx);
                        } else {
                            shell.set_service(key, &text, window, cx);
                        }
                    }
                },
            ));
            inputs.insert(key.name(), input);
        }
        let tint = cx.new(|cx| InputState::new(window, cx).placeholder("#8ccaff"));
        subscriptions.push(
            cx.subscribe_in(&tint, window, |shell, input, event, window, cx| {
                let Some(ui) = &mut shell.settings else {
                    return;
                };
                if saves(ui, TINT, event) {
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
                    if ui.section == Section::Service {
                        let login = login::status();
                        if login != ui.login {
                            ui.login = login;
                            cx.notify();
                        }
                    }
                    if ui.section == Section::AgentCursor
                        && ui.search.read(cx).value().trim().is_empty()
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
        let mut engines = engines::EnginesUi::new(window, cx);
        subscriptions.append(&mut engines.subscriptions);
        let preview = cx.new(|cx| preview::Preview::new(window, cx));
        subscriptions.push(cx.observe(&preview, |_, _, cx| cx.notify()));
        let mut ui = SettingsUi {
            preview,
            advanced: false,
            state_dir,
            section: Section::default(),
            search,
            mark: None,
            running: None,
            rows: Ok(Vec::new()),
            cursor: Ok(CursorSettings::default()),
            presets: Library::default(),
            preset_notice: None,
            undo: None,
            preset_name,
            inputs,
            engines,
            sliders,
            tint,
            errors: HashMap::new(),
            typed: HashSet::new(),
            read: [None; 4],
            restart: Restart::Idle,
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

    fn set_service(&mut self, key: Key, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        let unchanged = self
            .settings
            .as_ref()
            .and_then(|ui| ui.row(key))
            .is_some_and(|row| row.value == text.trim());
        if unchanged {
            if let Some(ui) = &mut self.settings {
                ui.errors.remove(key.name());
                ui.typed.remove(key.name());
                cx.notify();
            }
            return;
        }
        self.edit_settings(key.name(), window, cx, |dir| {
            model::set_service(dir, key, text)
        });
    }

    /// Adds what the ports' field holds to the list. An emptied field only
    /// takes its refusal back.
    fn add_ports(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.edit_settings(Key::PortRange.name(), window, cx, |dir| {
            if text.trim().is_empty() {
                return Ok(());
            }
            model::add_ports(dir, text)
        });
    }

    /// Runs one write and shows its result: the file's new values, or the
    /// refusal next to the control.
    fn edit_settings(
        &mut self,
        id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
        write: impl FnOnce(&Path) -> Result<(), String>,
    ) {
        let Some(ui) = &mut self.settings else {
            return;
        };
        match write(&ui.state_dir) {
            Ok(()) => {
                ui.errors.remove(id);
                ui.typed.remove(id);
                if id == PRESETS {
                    ui.preset_notice = None;
                }
                ui.reload(window, cx);
                // The running service's values change only for settings
                // it reads live; ask again so their notes stay true.
                self.send(Command::Settings, cx);
            }
            Err(error) => {
                ui.errors.insert(id.to_owned(), error);
            }
        }
        cx.notify();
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
        match login::set(choice) {
            Ok(()) => ui.errors.remove(LOGIN),
            Err(error) => ui.errors.insert(LOGIN.to_owned(), error),
        };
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
        if let Some(ui) = &mut self.settings {
            ui.section = section;
            ui.mark = None;
            if section != Section::Passwords {
                // Shown passwords stay only while their section is open.
                ui.passwords = None;
            }
            if section == Section::Passwords {
                self.prepare_passwords();
            }
            self.settings_scroll.set_offset(gpui::point(px(0.), px(0.)));
            if section == Section::Agents {
                self.agent_apps(None, cx);
            }
            cx.notify();
        }
    }

    pub(super) fn open_settings_section(
        &mut self,
        section: Section,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if section == Section::Import {
            self.prepare_cookie_import(window, cx);
        }
        if let Some(ui) = &self.settings {
            show(&ui.search, "", window, cx);
        }
        self.select_settings_section(section, cx);
    }

    /// The sidebar's section list while the view is open.
    pub(super) fn settings_nav(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let collapsed = self.sidebar_collapsed;
        let current = self.settings.as_ref().map(|ui| ui.section);
        div()
            .id("settings-sections")
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .gap(theme::ui(2.))
            .px(theme::ui(6.))
            .overflow_y_scroll()
            .children(Section::ALL.into_iter().map(|section| {
                let active = current == Some(section);
                let label = section.label();
                div()
                    .id(SharedString::from(format!("settings-{label}")))
                    .h(theme::ui(ROW_HEIGHT))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap_2()
                    .rounded(theme::RADIUS_SM)
                    .text_size(theme::ui(theme::TEXT_SM))
                    .text_color(if active { theme::FG } else { theme::FG_2 })
                    .when(active, |row| row.bg(theme::SURFACE_2))
                    .when(!active, |row| row.hover(|row| row.bg(theme::SURFACE)))
                    .map(|row| {
                        if collapsed {
                            row.justify_center()
                                .tooltip(move |window, cx| Tooltip::new(label).build(window, cx))
                        } else {
                            row.pl(theme::ui(8.))
                        }
                    })
                    .child(
                        Icon::new(section_icon(section))
                            .size(theme::ui(14.))
                            .text_color(if active { theme::FG } else { theme::FG_3 }),
                    )
                    .when(!collapsed, |row| row.child(label))
                    .on_click(cx.listener(move |shell, _, window, cx| {
                        shell.open_settings_section(section, window, cx);
                    }))
            }))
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
        let section = self.settings.as_ref().map_or("", |ui| ui.section.label());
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
            .when_some(self.settings.as_ref(), |header, ui| {
                header.child(div().flex_1()).child(
                    div().w(theme::ui(224.)).min_w_0().child(
                        Input::new(&ui.search)
                            .small()
                            .bg(theme::BG)
                            .border_color(theme::LINE)
                            .rounded(theme::RADIUS_SM),
                    ),
                )
            })
    }

    /// The selected section's controls, over the hidden page.
    pub(super) fn settings_page(&self, height: gpui::Pixels, cx: &mut Context<Self>) -> AnyElement {
        let Some(ui) = &self.settings else {
            return div().into_any_element();
        };
        let section = ui.section;
        let query = ui.search.read(cx).value();
        // The cursor preview stays in view above its settings when that
        // leaves them enough room.
        let preview = (section == Section::AgentCursor
            && query.trim().is_empty()
            && height >= theme::ui(PINNED_PREVIEW))
        .then(|| ui.cursor.as_ref().ok())
        .flatten();
        let pinned = preview.map(|cursor| {
            div()
                .flex_shrink_0()
                .max_w(page_width())
                .flex()
                .flex_col()
                .gap(theme::ui(10.))
                .px(theme::ui(28.))
                .pt(theme::ui(16.))
                .pb(theme::ui(4.))
                .child(Self::cursor_heading(ui, cx))
                .child(preview::panel(ui, *cursor, cx))
        });
        let is_pinned = pinned.is_some();
        let page = div()
            .id("settings-page")
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .rounded(theme::RADIUS_MD)
            .bg(theme::SURFACE)
            .overflow_y_scroll()
            .track_scroll(&self.settings_scroll)
            .capture_any_mouse_down(cx.listener(|shell, _, _, cx| shell.clear_settings_mark(cx)))
            .child(
                div()
                    .max_w(page_width())
                    .flex()
                    .flex_col()
                    .gap_4()
                    .px(theme::ui(28.))
                    .py(theme::ui(24.))
                    .map(|page| {
                        if !query.trim().is_empty() {
                            return page.child(self.settings_search_results(&query, cx));
                        }
                        if is_pinned {
                            return page.pt_3().child(self.cursor_controls(ui, cx));
                        }
                        page.child(
                            ui.mark_row(
                                Target::Section,
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_lg()
                                            .text_color(theme::FG)
                                            .child(section.label()),
                                    )
                                    .child(div().text_color(theme::FG_2).child(
                                        if section == Section::Profile {
                                            model::profile_description(super::profile::available())
                                        } else {
                                            section.description()
                                        },
                                    )),
                            ),
                        )
                        .map(|page| {
                            if section == Section::Profile {
                                page
                            } else if section == Section::Appearance {
                                page.child(card().child(Self::size_row(ui, cx)))
                            } else if section == Section::Import {
                                page.child(self.cookie_import_controls(ui, cx))
                            } else if section == Section::Updates {
                                page.child(self.updates_controls(cx))
                            } else if section == Section::Passwords {
                                page.child(self.passwords_controls(ui, cx))
                            } else if section == Section::AgentCursor {
                                page.children(ui.cursor.as_ref().ok().map(|cursor| {
                                    div()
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
                                        .child(preview::panel(ui, *cursor, cx))
                                }))
                                .child(self.cursor_controls(ui, cx))
                            } else if section == Section::Agents {
                                page.child(self.agent_apps_card(ui, cx))
                                    .child(self.service_controls(ui, section, cx))
                            } else if section == Section::Search {
                                page.child(self.service_controls(ui, section, cx))
                                    .child(self.engines_card(ui, cx))
                                    .child(Self::address_prefixes(ui))
                            } else {
                                page.child(self.service_controls(ui, section, cx))
                            }
                        })
                    }),
            );
        let Some(pinned) = pinned else {
            return page.into_any_element();
        };
        div()
            .absolute()
            .inset_0()
            .flex()
            .flex_col()
            .rounded(theme::RADIUS_MD)
            .bg(theme::SURFACE)
            .child(pinned)
            .child(div().relative().flex_1().min_h_0().child(page))
            .into_any_element()
    }

    /// The section's title with the preview's button, in one row.
    fn cursor_heading(ui: &SettingsUi, cx: &mut Context<Self>) -> AnyElement {
        ui.mark_row(
            Target::Section,
            div()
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
                .child(preview::play_button(ui, cx)),
        )
    }

    fn address_prefixes(ui: &SettingsUi) -> AnyElement {
        card()
            .child(
                ui.mark_row(
                    Target::Prefixes,
                    div()
                        .px(theme::ui(14.))
                        .py(theme::ui(10.))
                        .text_color(theme::FG)
                        .child(address_prefix::LIST_TITLE),
                ),
            )
            .children(Prefix::ALL.into_iter().map(|prefix| {
                setting_row(
                    prefix.spellings().join(" / "),
                    Some(prefix.description()),
                    None,
                    None,
                    div().into_any_element(),
                )
            }))
            .into_any_element()
    }

    fn settings_search_results(&self, text: &str, cx: &mut Context<Self>) -> impl IntoElement {
        let hits = settings_search::find(text);
        div()
            .flex()
            .flex_col()
            .gap_1()
            .when(hits.is_empty(), |field| {
                field.child(div().text_color(theme::FG_2).child("No matching settings"))
            })
            .children(hits.into_iter().enumerate().map(|(index, hit)| {
                let entry = hit.entry;
                Button::new(("settings-result", index))
                    .ghost()
                    .small()
                    .w_full()
                    .accessibility_label(format!("{}, {}", entry.title, entry.section.label()))
                    // The button centres its content, so one child fills it.
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .gap_2()
                            .child(div().text_color(theme::FG).child(entry.title.clone()))
                            .child(div().text_color(theme::FG_3).child(entry.section.label())),
                    )
                    .on_click(cx.listener(move |shell, _, window, cx| {
                        shell.jump_to_setting(entry, window, cx);
                    }))
            }))
    }

    fn engine_choices(row: &ServiceRow, cx: &mut Context<Self>) -> AnyElement {
        let key = row.key;
        let mut choices = div().flex().flex_wrap().gap_1();
        for (value, label) in [
            ("automatic", "Automatic"),
            ("webkit", "WebKit"),
            ("chromium", "Chromium"),
        ] {
            choices = choices.child(
                Button::new(SharedString::from(format!("{}-{value}", key.name())))
                    .small()
                    .label(label)
                    .selected(row.value == value)
                    .on_click(cx.listener(move |shell, _, window, cx| {
                        shell.set_service(key, value, window, cx);
                    })),
            );
        }
        // A file copied from Linux can still have Firefox selected.
        if row.value == "firefox" {
            choices = choices.child(
                Button::new("linux-firefox")
                    .small()
                    .label("Firefox")
                    .selected(true)
                    .disabled(true),
            );
        }
        choices.into_any_element()
    }

    fn service_controls(
        &self,
        ui: &SettingsUi,
        section: Section,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let rows = match &ui.rows {
            Ok(rows) => rows,
            Err(error) => return problem(error.clone()),
        };
        card()
            .children((section == Section::Service).then(|| self.login_row(ui, cx)))
            .children(
                rows.iter()
                    .filter(|row| section.keys().contains(&row.key))
                    .map(|row| {
                        let key = row.key;
                        let control = if matches!(key, Key::PersonalEngine | Key::AgentEngine) {
                            Self::engine_choices(row, cx)
                        } else if key == Key::SearchEngine {
                            div()
                                .max_w(theme::ui(2. * CONTROL_WIDTH))
                                .truncate()
                                .text_color(theme::FG_2)
                                .child(Self::default_engine_label(ui, &row.value))
                                .into_any_element()
                        } else if let Some((on, off)) = model::switch_values(key) {
                            let shell = cx.entity().downgrade();
                            Switch::new(SharedString::from(key.name()))
                                .with_size(theme::switch_size())
                                .checked(row.value == on)
                                .accessibility_label(model::key_label(key))
                                .on_click(move |checked, window, cx| {
                                    let value = if *checked { on } else { off };
                                    let _ = shell.update(cx, |shell, cx| {
                                        shell.set_service(key, value, window, cx);
                                    });
                                })
                                .into_any_element()
                        } else {
                            let input = &ui.inputs[key.name()];
                            div()
                                .w(theme::ui(CONTROL_WIDTH))
                                .child(
                                    Input::new(input)
                                        .small()
                                        .bg(theme::BG)
                                        .border_color(theme::LINE)
                                        .rounded(theme::RADIUS_SM),
                                )
                                .into_any_element()
                        };
                        let setting = setting_row(
                            model::key_label(key),
                            Some(if matches!(key, Key::PersonalEngine | Key::AgentEngine) {
                                model::key_hint(key).to_owned()
                            } else if model::applies_live(key) {
                                format!("{} · applies at once", model::key_hint(key))
                            } else {
                                format!("{} · needs a restart", model::key_hint(key))
                            }),
                            row.pending.clone(),
                            ui.errors.get(key.name()).cloned(),
                            control,
                        );
                        let setting = if key == Key::PortRange {
                            let list = Self::port_list(&row.value, cx);
                            div().child(setting).child(list).into_any_element()
                        } else {
                            setting
                        };
                        ui.mark_row(Target::Key(key), setting)
                    }),
            )
            .children(self.restart_row(ui, rows, cx))
            .child(
                div()
                    .px(theme::ui(14.))
                    .py(theme::ui(10.))
                    .text_size(theme::ui(theme::TEXT_XS))
                    .text_color(theme::FG_3)
                    .child(format!(
                        "Saved in {}, the file clast-browser config edits. The browser service reads it when it starts.",
                        service::path(&ui.state_dir).display()
                    )),
            )
            .into_any_element()
    }

    /// The listed ports, each with a button that takes it off, and the way
    /// back to the default.
    fn port_list(value: &str, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let items = model::port_items(value);
        let only = items.len() == 1;
        let rows: Vec<_> = items
            .into_iter()
            .enumerate()
            .map(|(at, item)| {
                let item = item.to_owned();
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .text_color(theme::FG_2)
                    .child(item.clone())
                    .child(
                        Button::new(("remove-ports", at))
                            .ghost()
                            .xsmall()
                            .icon(IconName::Close)
                            .disabled(only)
                            .tooltip(if only {
                                "The list keeps one entry".to_owned()
                            } else {
                                format!("Remove {item}")
                            })
                            .accessibility_label(format!("Remove {item}"))
                            .on_click(cx.listener(move |shell, _, window, cx| {
                                shell.edit_settings(Key::PortRange.name(), window, cx, |dir| {
                                    model::remove_ports(dir, &item)
                                });
                            })),
                    )
            })
            .collect();
        let default = Key::PortRange.default_text();
        let reset = (value != default).then(|| {
            div().flex().child(
                Button::new("reset-ports")
                    .ghost()
                    .xsmall()
                    .icon(IconName::RotateCcw)
                    .label(format!("Reset to {default}"))
                    .on_click(cx.listener(|shell, _, window, cx| {
                        shell.edit_settings(Key::PortRange.name(), window, cx, |dir| {
                            model::set_service(dir, Key::PortRange, Key::PortRange.default_text())
                        });
                    })),
            )
        });
        div()
            .flex()
            .flex_col()
            .gap_1()
            .px(theme::ui(14.))
            .py(theme::ui(8.))
            .border_b_1()
            .border_color(theme::LINE)
            .children(rows)
            .children(reset)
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
                ui.errors.get(LOGIN).cloned(),
                control.into_any_element(),
            ),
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

    /// Restart browser, offered while a saved value waits for a restart.
    fn restart_row(
        &self,
        ui: &SettingsUi,
        rows: &[ServiceRow],
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let waiting = rows.iter().filter(|row| row.pending.is_some()).count();
        if waiting == 0 && ui.restart == Restart::Idle {
            return None;
        }
        let running = ui.restart == Restart::Running;
        let hint = match waiting {
            0 => None,
            1 => Some("1 saved setting waits for a restart. Your tabs open again after it.".into()),
            n => Some(format!(
                "{n} saved settings wait for a restart. Your tabs open again after it."
            )),
        };
        let error = match &ui.restart {
            Restart::Refused(message) => {
                let mut chars = message.chars();
                let first = chars.next().map(|c| c.to_uppercase().collect::<String>());
                Some(format!(
                    "{}{}. End those sessions or revoke those agents, then restart.",
                    first.unwrap_or_default(),
                    chars.as_str()
                ))
            }
            _ => None,
        };
        let button = Button::new("restart-browser")
            .small()
            .icon(IconName::RotateCcw)
            .label(if running {
                "Restarting…"
            } else {
                "Restart browser"
            })
            .loading(running)
            .disabled(running || !self.can_act())
            .on_click(cx.listener(|shell, _, _, cx| shell.restart_browser(cx)));
        Some(setting_row(
            "Restart browser",
            hint,
            None,
            error,
            button.into_any_element(),
        ))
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
                ui.errors.get("colour.tint").cloned(),
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .w(theme::ui(CONTROL_WIDTH))
                    .child(
                        Input::new(&ui.tint)
                            .small()
                            .bg(theme::BG)
                            .border_color(theme::LINE)
                            .rounded(theme::RADIUS_SM),
                    )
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
    ) {
        let mut notice = None;
        self.edit_settings(PRESETS, window, cx, |dir| write(dir).map(|n| notice = n));
        if let Some(ui) = &mut self.settings
            && !ui.errors.contains_key(PRESETS)
        {
            // Only the change that replaces the values keeps an undo point.
            ui.undo = None;
            if notice.is_some() {
                ui.preset_notice = notice;
            }
            cx.notify();
        }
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
        self.edit_presets(window, cx, write);
        if let Some(ui) = &mut self.settings
            && !ui.errors.contains_key(PRESETS)
            && point.is_some()
        {
            ui.undo = point;
        }
    }

    fn save_preset(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ui) = &self.settings else {
            return;
        };
        let name = ui.preset_name.read(cx).value().to_string();
        self.edit_presets(window, cx, |dir| model::save_preset(dir, &name));
        if let Some(ui) = &self.settings
            && !ui.errors.contains_key(PRESETS)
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
                div().flex_1().min_w(theme::ui(160.)).child(
                    Input::new(&ui.preset_name)
                        .small()
                        .bg(theme::BG)
                        .border_color(theme::LINE)
                        .rounded(theme::RADIUS_SM),
                ),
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
                        shell.edit_presets(window, cx, |dir| model::rename_preset(dir, &from, &to));
                        if let Some(ui) = &shell.settings
                            && !ui.errors.contains_key(PRESETS)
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
                        if let Some(ui) = &mut shell.settings
                            && !ui.errors.contains_key(PRESETS)
                        {
                            ui.undo = None;
                        }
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
                ui.errors
                    .get(PRESETS)
                    .map(|error| note(error.clone(), theme::NEGATIVE)),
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
                ui.errors.get(&knob_id(knob)).cloned(),
                control.into_any_element(),
            ),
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

fn card() -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .rounded(theme::RADIUS_MD)
        .border_1()
        .border_color(theme::LINE)
        .bg(theme::BG)
}

fn problem(message: String) -> AnyElement {
    card()
        .px(theme::ui(14.))
        .py(theme::ui(12.))
        .text_color(theme::NEGATIVE)
        .child(message)
        .into_any_element()
}

/// A label and its notes on the left, the control on the right.
fn setting_row(
    label: impl Into<SharedString>,
    hint: Option<String>,
    pending: Option<String>,
    error: Option<String>,
    control: AnyElement,
) -> AnyElement {
    let note = |text: String, color: theme::Oklch| {
        div()
            .text_size(theme::ui(theme::TEXT_XS))
            .text_color(color)
            .child(text)
    };
    div()
        .flex()
        // A control that leaves the label too little room goes under it.
        .flex_wrap()
        .items_center()
        .gap_x_4()
        .gap_y_2()
        .px(theme::ui(14.))
        .py(theme::ui(10.))
        .border_b_1()
        .border_color(theme::LINE)
        .child(
            div()
                .flex_1()
                .min_w(theme::ui(130.))
                .flex()
                .flex_col()
                .gap(theme::ui(2.))
                .child(div().text_color(theme::FG).child(label.into()))
                .children(hint.map(|hint| note(hint, theme::FG_3)))
                .children(pending.map(|pending| note(pending, theme::INFO)))
                .children(error.map(|error| note(error, theme::NEGATIVE))),
        )
        .child(div().flex_shrink_0().max_w_full().child(control))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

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

    /// #412: the ports' field adds to the list and empties; a refused entry
    /// stays in it with the reason, until it is emptied.
    #[gpui::test]
    fn the_ports_field_adds_to_the_list(cx: &mut TestAppContext) {
        cx.update(gpui_component::init);
        let dir = tempfile::tempdir().unwrap();
        let preferences = Some(dir.path().to_owned());
        let window = cx.add_window(move |window, cx| {
            let (actions, _) = mpsc::channel(8);
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, preferences)
        });
        let name = Key::PortRange.name();
        // Types `text` and presses Enter: the list, the field, the refusal.
        let enter = |cx: &mut TestAppContext, text: &str| {
            window
                .update(cx, |shell, window, cx| {
                    let ui = shell.settings.as_mut().unwrap();
                    ui.typed.insert(name.to_owned());
                    show(&ui.inputs[name], text, window, cx);
                    shell.add_ports(text, window, cx);
                    let ui = shell.settings.as_ref().unwrap();
                    (
                        ui.row(Key::PortRange).unwrap().value.clone(),
                        ui.inputs[name].read(cx).value().to_string(),
                        ui.errors.get(name).cloned(),
                    )
                })
                .unwrap()
        };
        window
            .update(cx, |shell, window, cx| {
                assert!(shell.show_settings(window, cx));
                let ui = shell.settings.as_ref().unwrap();
                assert_eq!(ui.inputs[name].read(cx).value(), "");
            })
            .unwrap();
        let listed = "3000-9999, 80".to_owned();
        assert_eq!(enter(cx, "80"), (listed.clone(), String::new(), None));
        let (value, field, refused) = enter(cx, "99999");
        assert_eq!((&value, field.as_str()), (&listed, "99999"));
        assert!(refused.unwrap().contains("from 1 to 65535"));
        assert_eq!(enter(cx, " "), (listed, String::new(), None));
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
