//! The settings: a list of sections, a search over their rows, and the
//! controls for `settings.toml`. A window adds what only its system has.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use clast_browser_sdk::settings::{self as service, Key, Setting};
use gpui::{
    AnyElement, App, Context, Entity, EventEmitter, FocusHandle, Focusable as _, ScrollHandle,
    SharedString, Subscription, Task, Window, div, prelude::*, px,
};
use gpui_component::{
    Disableable as _, Icon, Selectable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    input::{Input, InputEvent, InputState},
    switch::Switch,
    tooltip::Tooltip,
};
use gpui_kit_assets::IconName;

use super::theme;
use crate::address_prefix::{self, Prefix};
use crate::settings::{self as model, Section, ServiceRow};
use crate::settings_search::{self, Entry, Target};
use crate::{INTERFACE_SIZES, save_interface_size};

pub(crate) mod agents;
mod cursor;
mod engines;

/// How often an open view looks for hand edits to the files.
pub(crate) const POLL: Duration = Duration::from_secs(1);
pub(crate) const CONTROL_WIDTH: f32 = 180.;
const ROW_HEIGHT: f32 = 30.;
/// The Interface size buttons' id and error key.
pub(crate) const SIZE: &str = "interface-size";

/// What the person did that the view's window acts on.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum SettingsEvent {
    /// This section shows now.
    Opened(Section),
    /// A value was written. The window reads what the service runs with and
    /// hands it to [`SettingsView::show_running`].
    Saved,
    /// Restart the service.
    Restart,
}

/// Which settings a window has.
pub(crate) struct Offer {
    pub sections: &'static [Section],
    /// Rows of these sections that do nothing on its system.
    pub without: &'static [Target],
    /// The engines to choose from, as the file names them.
    pub engines: &'static [&'static str],
    pub describe: fn(Section) -> &'static str,
    /// The keys that change the interface size, if the window has any.
    pub size_hint: Option<&'static str>,
    /// The window can restart the service for values that wait for it.
    pub restarts: bool,
    /// Whether the person asked the system for less motion.
    pub reduce_motion: fn() -> bool,
}

impl Offer {
    fn keys(&self, section: Section) -> impl Iterator<Item = Key> + use<'_> {
        let keys = section.keys().iter().copied();
        keys.filter(|&key| !self.without.contains(&Target::Key(key)))
    }

    pub(crate) fn has(&self, entry: &Entry) -> bool {
        self.sections.contains(&entry.section) && !self.without.contains(&entry.target)
    }

    fn find(&self, text: &str) -> Vec<&'static Entry> {
        let hits = settings_search::find(text).into_iter();
        hits.map(|hit| hit.entry)
            .filter(|entry| self.has(entry))
            .collect()
    }
}

/// What the window adds to the section on show.
#[derive(Default)]
pub(crate) struct Own {
    /// A row above the file's, in their card.
    pub row: Option<AnyElement>,
    /// What comes before the file's rows.
    pub above: Option<AnyElement>,
}

/// Where Restart browser stands.
#[derive(Debug, Default, PartialEq)]
pub(crate) enum Restart {
    #[default]
    Idle,
    /// Asked; the window connects again once the service is back.
    Running,
    /// The service refused, naming the sessions that keep it running.
    Refused(String),
}

/// The row the person looked for.
struct Mark {
    target: Target,
    /// The page keeps the row in view, until the person scrolls.
    follow: bool,
}

/// The view's parts: the sections ([`Self::nav`]), the search field
/// ([`Self::search_field`]) and the section on show ([`Self::page`]). The
/// window places them.
pub(crate) struct SettingsView {
    state_dir: PathBuf,
    offer: Offer,
    section: Section,
    search: Entity<InputState>,
    mark: Option<Mark>,
    scroll: ScrollHandle,
    /// Of the list of sections.
    pub nav_scroll: ScrollHandle,
    /// Gets the focus once a search is over.
    focus: FocusHandle,
    /// The running service's settings, once it answered.
    running: Option<Vec<Setting>>,
    rows: Result<Vec<ServiceRow>, String>,
    inputs: HashMap<&'static str, Entity<InputState>>,
    /// The last refused value's message, by key (`tabs.max_loaded`,
    /// `glass.frost`).
    errors: HashMap<String, String>,
    /// Text fields the person typed in since their value was last saved.
    /// Only these keep their text over the file's, and only these save on
    /// blur, so a field that was merely focused never writes back a value
    /// the file has since moved past.
    typed: HashSet<String>,
    /// The refusals, by key, that [`Self::save_typed`] went to.
    told: HashSet<(&'static str, String)>,
    engines: engines::EnginesUi,
    /// `None` in a window without the section.
    cursor: Option<cursor::CursorUi>,
    agents: Entity<agents::AgentApps>,
    /// Where to look for the agents instead of the process's environment.
    pub agents_env: Option<crate::agents::Env>,
    /// The files' modification times when last read.
    read: [Option<SystemTime>; 2],
    pub restart: Restart,
    /// The window can ask for a restart now.
    pub ready: bool,
    _subscriptions: Vec<Subscription>,
    _poll: Task<()>,
}

impl EventEmitter<SettingsEvent> for SettingsView {}

/// Resizes the shell's own UI, and keeps the choice for the next start.
pub(crate) fn set_interface_size(dir: &Path, percent: u32, cx: &mut App) -> Result<(), String> {
    theme::set_interface_size(percent, cx);
    save_interface_size(dir, percent)
        .map_err(|error| format!("Could not save the interface size: {error}"))
}

pub(crate) fn modified(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// Sets a field's text; `set_value` emits no `Change`, so this does not
/// count as typing.
pub(crate) fn show(input: &Entity<InputState>, value: &str, window: &mut Window, cx: &mut App) {
    input.update(cx, |input, cx| {
        if input.value() != value {
            input.set_value(value.to_owned(), window, cx);
        }
    });
}

/// Never narrower than at 100%, which the cursor's sample pages need.
pub(crate) fn page_width() -> gpui::Pixels {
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

fn is_engine(key: Key) -> bool {
    matches!(key, Key::PersonalEngine | Key::AgentEngine)
}

impl SettingsView {
    pub fn new(
        state_dir: PathBuf,
        offer: Offer,
        focus: FocusHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut subscriptions = Vec::new();
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search settings"));
        subscriptions.push(
            cx.subscribe_in(
                &search,
                window,
                |view, input, event, window, cx| match event {
                    InputEvent::Change => {
                        view.scroll_to_top();
                        cx.notify();
                    }
                    InputEvent::Focus => view.clear_mark(cx),
                    InputEvent::PressEnter { .. } => {
                        let text = input.read(cx).value();
                        if let Some(entry) = view.offer.find(&text).first() {
                            view.jump(entry, window, cx);
                        }
                    }
                    _ => {}
                },
            ),
        );
        let mut inputs = HashMap::new();
        for key in Key::ALL.into_iter().filter(|&key| {
            model::switch_values(key).is_none() && !is_engine(key) && key != Key::SearchEngine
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
                move |view, input, event, window, cx| {
                    if view.saves(key.name(), event) {
                        let text = input.read(cx).value();
                        view.save_field(key, &text, window, cx);
                    }
                },
            ));
            inputs.insert(key.name(), input);
        }
        let poll = cx.spawn_in(window, async move |view, cx| {
            loop {
                cx.background_executor().timer(POLL).await;
                let open = view.update_in(cx, |view, window, cx| {
                    if view.stamps() != view.read {
                        // Unsaved typing, and any refusal of it, stay: the
                        // reload shows the file only in untouched fields.
                        view.reload(window, cx);
                    }
                    view.poll_cursor(window, cx);
                });
                if open.is_err() {
                    break;
                }
            }
        });
        let mut engines = engines::EnginesUi::new(window, cx);
        subscriptions.append(&mut engines.subscriptions);
        let cursor = (offer.sections.contains(&Section::AgentCursor))
            .then(|| cursor::CursorUi::new(offer.reduce_motion, window, cx));
        let agents = agents::agent_apps(cx);
        subscriptions.push(cx.observe(&agents, |_, _, cx| cx.notify()));
        let mut view = Self {
            section: offer.sections[0],
            state_dir,
            offer,
            search,
            mark: None,
            scroll: ScrollHandle::new(),
            nav_scroll: ScrollHandle::new(),
            focus,
            running: None,
            rows: Ok(Vec::new()),
            inputs,
            errors: HashMap::new(),
            typed: HashSet::new(),
            told: HashSet::new(),
            engines,
            cursor,
            agents,
            agents_env: None,
            read: [None; 2],
            restart: Restart::Idle,
            ready: false,
            _subscriptions: subscriptions,
            _poll: poll,
        };
        view.reload(window, cx);
        view.reload_cursor(window, cx);
        view
    }

    pub fn section(&self) -> Section {
        self.section
    }

    /// The setting the person looked for, until they do something else.
    pub fn marked(&self) -> Option<(Section, Target)> {
        Some((self.section, self.mark.as_ref()?.target))
    }

    /// Whether the hits of a search show in place of the section.
    pub fn searching(&self, cx: &App) -> bool {
        !self.search.read(cx).value().trim().is_empty()
    }

    /// Whether the rows of `section` are in the window.
    pub fn shows(&self, section: Section, cx: &App) -> bool {
        self.section == section && !self.searching(cx)
    }

    pub fn error(&self, id: &str) -> Option<&String> {
        self.errors.get(id)
    }

    /// Shows why a change of the window's own row failed, or that it worked.
    pub fn show_result(&mut self, id: &str, result: Result<(), String>) {
        match result {
            Ok(()) => self.errors.remove(id),
            Err(error) => self.errors.insert(id.to_owned(), error),
        };
    }

    pub fn is_typed(&self, id: &str) -> bool {
        self.typed.contains(id)
    }

    /// The value of `key` in the file, or its default.
    pub fn value(&self, key: Key) -> Option<&str> {
        Some(&self.row(key)?.value)
    }

    fn stamps(&self) -> [Option<SystemTime>; 2] {
        [
            modified(&service::path(&self.state_dir)),
            modified(&crate::search_engines::path(&self.state_dir)),
        ]
    }

    fn row(&self, key: Key) -> Option<&ServiceRow> {
        self.rows.as_ref().ok()?.iter().find(|row| row.key == key)
    }

    fn scroll_to_top(&self) {
        self.scroll.set_offset(gpui::point(px(0.), px(0.)));
    }

    /// Shows `section`.
    pub fn open(&mut self, section: Section, cx: &mut Context<Self>) {
        self.show_section(section, None, cx);
    }

    /// Shows the next section of the list, or the one before; the ends stay.
    pub fn step(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let sections = self.offer.sections;
        let at = sections.iter().position(|section| *section == self.section);
        let next = at.and_then(|at| {
            if forward {
                sections.get(at + 1)
            } else {
                sections.get(at.checked_sub(1)?)
            }
        });
        if let Some(&section) = next {
            self.end_search(window, cx);
            self.open(section, cx);
        }
    }

    fn show_section(&mut self, section: Section, target: Option<Target>, cx: &mut Context<Self>) {
        self.section = section;
        self.mark = None;
        self.scroll_to_top();
        if let Some(at) = self.offer.sections.iter().position(|s| *s == section) {
            self.nav_scroll.scroll_to_item(at);
        }
        if section == Section::Agents && self.has_agent_apps() {
            self.read_agents(cx);
        }
        if let (Some(Target::Knob(_, name)), Some(ui)) = (target, &mut self.cursor) {
            ui.reveal(name);
        }
        cx.emit(SettingsEvent::Opened(section));
        cx.notify();
    }

    pub fn end_search(&self, window: &mut Window, cx: &mut Context<Self>) {
        show(&self.search, "", window, cx);
    }

    /// Shows the entry's section and marks its row.
    pub fn jump(&mut self, entry: &Entry, window: &mut Window, cx: &mut Context<Self>) {
        self.go_to(entry.section, entry.target, window, cx);
    }

    fn go_to(
        &mut self,
        section: Section,
        target: Target,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.end_search(window, cx);
        self.show_section(section, Some(target), cx);
        self.mark = Some(Mark {
            target,
            follow: target != Target::Section,
        });
        self.focus.focus(window, cx);
    }

    pub fn clear_mark(&mut self, cx: &mut Context<Self>) {
        if self.mark.take().is_some() {
            cx.notify();
        }
    }

    pub fn mark_row(&self, target: Target, row: impl IntoElement) -> AnyElement {
        if let Some(mark) = self.mark.as_ref().filter(|mark| mark.target == target) {
            div()
                .id("marked-setting")
                .debug_selector(|| "marked-setting".to_owned())
                .relative()
                .bg(theme::SURFACE_3)
                .rounded(theme::RADIUS_SM)
                .child(row)
                .when(mark.follow, |row| row.child(self.keep_in_view()))
                .into_any_element()
        } else {
            row.into_any_element()
        }
    }

    /// Fills the marked row and scrolls the page to it, again when what is
    /// above it grows.
    fn keep_in_view(&self) -> impl IntoElement + use<> {
        let scroll = self.scroll.clone();
        gpui::canvas(
            move |row, window, cx| {
                let at = scroll.offset();
                let above = row.top() - scroll.bounds().top() - at.y;
                let to = (-above).clamp(-scroll.max_offset().y, px(0.));
                // Less than a point is rounding, and would never settle.
                if (to - at.y).abs() >= px(1.) {
                    scroll.set_offset(gpui::point(at.x, to));
                    window.defer(cx, |window, _| window.refresh());
                }
            },
            |_, (), _, _| {},
        )
        .absolute()
        .inset_0()
    }

    /// Takes what the service runs with; `None` when it does not answer.
    pub fn show_running(
        &mut self,
        running: Option<Vec<Setting>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.running = running;
        self.reload(window, cx);
    }

    /// Reads the files again and shows their values in every control without
    /// unsaved typing.
    fn reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.read = self.stamps();
        self.rows = model::service_rows(&self.state_dir, self.running.as_deref());
        self.engines.list = crate::search_engines::load(&self.state_dir);
        for row in self.rows.iter().flatten() {
            let name = row.key.name();
            // The ports' field adds to the list shown under it.
            let text = if row.key == Key::PortRange {
                ""
            } else {
                &row.value
            };
            if let Some(input) = self.inputs.get(name)
                && !self.typed.contains(name)
            {
                show(input, text, window, cx);
            }
        }
        self.keep_keys(window, cx);
        cx.notify();
    }

    /// A file that cannot be read shows no fields, and a field that is not
    /// drawn would swallow the window's keys.
    fn keep_keys(&self, window: &mut Window, cx: &mut Context<Self>) {
        let focused = |input: &Entity<InputState>| input.focus_handle(cx).is_focused(window);
        if self.rows.is_err() && self.inputs.values().any(focused) {
            self.focus.focus(window, cx);
        }
    }

    /// Whether `event` on the field `id` saves it: Enter always, blur only
    /// after typing. Typing marks the field.
    pub fn saves(&mut self, id: &str, event: &InputEvent) -> bool {
        match event {
            InputEvent::Change => {
                self.typed.insert(id.to_owned());
                self.told.retain(|(key, _)| *key != id);
                false
            }
            InputEvent::PressEnter { .. } => true,
            InputEvent::Blur => self.typed.contains(id),
            InputEvent::Focus => false,
        }
    }

    /// Runs one write and shows its result: the file's new values, or the
    /// refusal next to the control. Returns whether it was written.
    pub fn edit(
        &mut self,
        id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
        write: impl FnOnce(&Path) -> Result<(), String>,
    ) -> bool {
        let written = write(&self.state_dir);
        let saved = written.is_ok();
        match written {
            Ok(()) => {
                self.errors.remove(id);
                self.typed.remove(id);
                self.reload(window, cx);
                // The running service's values change only for settings
                // it reads live; ask again so their notes stay true.
                cx.emit(SettingsEvent::Saved);
            }
            Err(error) => {
                self.errors.insert(id.to_owned(), error);
            }
        }
        cx.notify();
        saved
    }

    fn set_service(&mut self, key: Key, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.value(key) == Some(text.trim()) {
            self.errors.remove(key.name());
            self.typed.remove(key.name());
            cx.notify();
            return;
        }
        self.edit(key.name(), window, cx, |dir| {
            model::set_service(dir, key, text)
        });
    }

    fn save_field(&mut self, key: Key, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        if key == Key::PortRange {
            self.add_ports(text, window, cx);
        } else {
            self.set_service(key, text, window, cx);
        }
    }

    /// Saves what the person typed and has not saved, for a window that
    /// goes on before the field hears that it lost the focus. Returns `false`
    /// after going to a refused field: once for each refusal, so the person
    /// reads why and can still leave.
    pub fn save_typed(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let typed = |key: &Key| self.typed.contains(key.name());
        let typed: Vec<_> = Key::ALL.into_iter().filter(typed).collect();
        for &key in &typed {
            let text = self.inputs[key.name()].read(cx).value();
            self.save_field(key, &text, window, cx);
        }
        for key in typed {
            let section = (self.offer.sections.iter()).find(|s| s.keys().contains(&key));
            if let (Some(error), Some(&section)) = (self.error(key.name()).cloned(), section)
                && self.told.insert((key.name(), error))
            {
                self.go_to(section, Target::Key(key), window, cx);
                self.inputs[key.name()].update(cx, |input, cx| input.focus(window, cx));
                self.keep_keys(window, cx);
                return false;
            }
        }
        self.save_typed_tint(window, cx)
    }

    /// Adds what the ports' field holds to the list. An emptied field only
    /// takes its refusal back.
    fn add_ports(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.edit(Key::PortRange.name(), window, cx, |dir| {
            if text.trim().is_empty() {
                return Ok(());
            }
            model::add_ports(dir, text)
        });
    }

    /// The list of sections. `collapsed` shows their icons only.
    pub fn nav(&self, collapsed: bool, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        div()
            .id("settings-sections")
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .gap(theme::ui(2.))
            .px(theme::ui(6.))
            .overflow_y_scroll()
            .track_scroll(&self.nav_scroll)
            .children(self.offer.sections.iter().map(|&section| {
                let active = self.section == section;
                let label = section.label();
                div()
                    .id(SharedString::from(format!("settings-{label}")))
                    .debug_selector(move || format!("settings-{label}"))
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
                    .on_click(cx.listener(move |view, _, window, cx| {
                        view.end_search(window, cx);
                        view.open(section, cx);
                    }))
            }))
    }

    #[cfg(test)]
    pub fn field(&self, key: Key) -> Entity<InputState> {
        self.inputs[key.name()].clone()
    }

    /// The search field, for the window's top strip.
    pub fn search_field(&self) -> impl IntoElement + use<> {
        div()
            .w(theme::ui(224.))
            .min_w_0()
            .child(text_field(&self.search))
    }

    /// The section on show, or the hits of a search, in a window `height` tall.
    pub fn page(&self, own: Own, height: gpui::Pixels, cx: &mut Context<Self>) -> AnyElement {
        let cursor = (self.cursor.as_ref()).filter(|_| self.shows(Section::AgentCursor, cx));
        let (cursor, pinned) = cursor.map(|ui| self.cursor_section(ui, height, cx)).unzip();
        let pinned = pinned.flatten();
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
            .track_scroll(&self.scroll)
            .capture_any_mouse_down(cx.listener(|view, _, _, cx| view.clear_mark(cx)))
            .on_scroll(cx.listener(|view, _, _, cx| {
                if let Some(mark) = view.mark.as_mut().filter(|mark| mark.follow) {
                    mark.follow = false;
                    cx.notify();
                }
            }))
            .child(
                div()
                    .max_w(page_width())
                    .flex()
                    .flex_col()
                    .gap_4()
                    .px(theme::ui(28.))
                    .py(theme::ui(24.))
                    .map(|page| {
                        if self.searching(cx) {
                            return page.child(self.search_results(cx));
                        }
                        let page = if is_pinned {
                            page.pt_3()
                        } else {
                            page.child(self.heading())
                        };
                        page.children(own.above)
                            .children(cursor)
                            .when(
                                self.section == Section::Agents && self.has_agent_apps(),
                                |page| page.child(self.agent_apps_card(cx)),
                            )
                            .when(self.section == Section::Appearance, |page| {
                                page.child(card().child(self.size_row(cx)))
                            })
                            .children(self.service_controls(own.row, cx))
                            .when(self.section == Section::Search, |page| {
                                let listed = !self.offer.without.contains(&Target::Prefixes);
                                page.child(self.engines_card(cx))
                                    .when(listed, |page| page.child(self.address_prefixes()))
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

    fn heading(&self) -> AnyElement {
        self.mark_row(
            Target::Section,
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .text_lg()
                        .text_color(theme::FG)
                        .child(self.section.label()),
                )
                .child(
                    div()
                        .text_color(theme::FG_2)
                        .child((self.offer.describe)(self.section)),
                ),
        )
    }

    fn search_results(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let hits = self.offer.find(&self.search.read(cx).value());
        div()
            .flex()
            .flex_col()
            .gap_1()
            .when(hits.is_empty(), |field| {
                field.child(div().text_color(theme::FG_2).child("No matching settings"))
            })
            .children(hits.into_iter().enumerate().map(|(index, entry)| {
                Button::new(("settings-result", index))
                    .ghost()
                    .small()
                    .w_full()
                    // A long title takes a second line.
                    .h_auto()
                    .min_h_6()
                    .accessibility_label(format!("{}, {}", entry.title, entry.section.label()))
                    // The button centres its content, so one child fills it.
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_wrap()
                            .gap_x_2()
                            // The button cuts its content off at the line box.
                            .py_0p5()
                            .child(
                                div()
                                    .debug_selector(move || format!("settings-result-{index}"))
                                    .max_w_full()
                                    .whitespace_normal()
                                    .text_color(theme::FG)
                                    .child(entry.title.clone()),
                            )
                            .child(div().text_color(theme::FG_3).child(entry.section.label())),
                    )
                    .on_click(cx.listener(move |view, _, window, cx| view.jump(entry, window, cx)))
            }))
    }

    fn size_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let sizes = INTERFACE_SIZES.into_iter().map(|percent| {
            let chosen = theme::interface_size() == percent;
            let button = Button::new((SIZE, percent as usize))
                .small()
                .label(format!("{percent}%"))
                .accessibility_label(format!("{}: {percent}%", model::SIZE_LABEL))
                .selected(chosen)
                .toggled(chosen)
                .on_click(cx.listener(move |view, _, _, cx| {
                    let result = set_interface_size(&view.state_dir, percent, cx);
                    view.show_result(SIZE, result);
                    cx.notify();
                }));
            div()
                .debug_selector(move || format!("{SIZE}-{percent}"))
                .child(button)
        });
        self.mark_row(
            Target::InterfaceSize,
            setting_row(
                model::SIZE_LABEL,
                self.offer.size_hint.map(str::to_owned),
                None,
                self.errors.get(SIZE).cloned(),
                div()
                    .flex()
                    .flex_wrap()
                    .gap_1()
                    .children(sizes)
                    .into_any_element(),
            ),
        )
    }

    fn engine_choices(&self, row: &ServiceRow, cx: &mut Context<Self>) -> AnyElement {
        let key = row.key;
        let button = |value: &str| {
            Button::new(SharedString::from(format!("{}-{value}", key.name())))
                .small()
                .label(model::engine_label(value))
                .selected(row.value == value)
        };
        let engines = self.offer.engines;
        // A file copied from another system can name an engine this one has
        // not.
        let foreign = !engines.contains(&row.value.as_str());
        div()
            .flex()
            .flex_wrap()
            .gap_1()
            .children(engines.iter().map(|&value| {
                button(value).on_click(cx.listener(move |view, _, window, cx| {
                    view.set_service(key, value, window, cx);
                }))
            }))
            .when(foreign, |choices| {
                choices.child(button(&row.value).disabled(true))
            })
            .into_any_element()
    }

    /// The section's rows of `settings.toml`; `None` when it has none.
    fn service_controls(
        &self,
        first: Option<AnyElement>,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let keys: Vec<_> = self.offer.keys(self.section).collect();
        if keys.is_empty() {
            return None;
        }
        let rows = match &self.rows {
            Ok(rows) => rows,
            Err(error) => return Some(problem(error.clone())),
        };
        let shown = rows.iter().filter(|row| keys.contains(&row.key));
        let card = card()
            .children(first)
            .children(shown.map(|row| self.service_row(row, cx)))
            .children(self.restart_row(rows, cx))
            .child(
                div()
                    .px(theme::ui(14.))
                    .py(theme::ui(10.))
                    .text_size(theme::ui(theme::TEXT_XS))
                    .text_color(theme::FG_3)
                    .child(model::saved_note(&self.state_dir, &keys)),
            );
        Some(card.into_any_element())
    }

    fn service_row(&self, row: &ServiceRow, cx: &mut Context<Self>) -> AnyElement {
        let key = row.key;
        let control = if is_engine(key) {
            self.engine_choices(row, cx)
        } else if key == Key::SearchEngine {
            div()
                .max_w(theme::ui(2. * CONTROL_WIDTH))
                .truncate()
                .text_color(theme::FG_2)
                .child(self.default_engine_label(&row.value))
                .into_any_element()
        } else if let Some((on, off)) = model::switch_values(key) {
            let view = cx.entity().downgrade();
            Switch::new(SharedString::from(key.name()))
                .with_size(theme::switch_size())
                .checked(row.value == on)
                .accessibility_label(model::key_label(key))
                .on_click(move |checked, window, cx| {
                    let value = if *checked { on } else { off };
                    let _ = view.update(cx, |view, cx| view.set_service(key, value, window, cx));
                })
                .into_any_element()
        } else {
            div()
                .w(theme::ui(CONTROL_WIDTH))
                .debug_selector(|| format!("field-{}", key.name()))
                .child(text_field(&self.inputs[key.name()]))
                .into_any_element()
        };
        let hint = model::key_hint(key);
        let setting = setting_row(
            model::key_label(key),
            Some(if is_engine(key) {
                hint.to_owned()
            } else {
                format!("{hint} · {}", model::applies(key))
            }),
            row.pending.clone(),
            self.errors.get(key.name()).cloned(),
            control,
        );
        let setting = if key == Key::PortRange {
            let list = Self::port_list(&row.value, cx);
            div().child(setting).child(list).into_any_element()
        } else {
            setting
        };
        self.mark_row(Target::Key(key), setting)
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
                            .on_click(cx.listener(move |view, _, window, cx| {
                                view.edit(Key::PortRange.name(), window, cx, |dir| {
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
                    .on_click(cx.listener(|view, _, window, cx| {
                        view.edit(Key::PortRange.name(), window, cx, |dir| {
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

    /// Restart browser, offered while a saved value waits for a restart.
    fn restart_row(&self, rows: &[ServiceRow], cx: &mut Context<Self>) -> Option<AnyElement> {
        let waiting = rows.iter().filter(|row| row.pending.is_some()).count();
        if !self.offer.restarts || waiting == 0 && self.restart == Restart::Idle {
            return None;
        }
        let running = self.restart == Restart::Running;
        let hint = match waiting {
            0 => None,
            1 => Some("1 saved setting waits for a restart. Your tabs open again after it.".into()),
            n => Some(format!(
                "{n} saved settings wait for a restart. Your tabs open again after it."
            )),
        };
        let error = match &self.restart {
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
            .disabled(running || !self.ready)
            .on_click(cx.listener(|_, _, _, cx| cx.emit(SettingsEvent::Restart)));
        Some(setting_row(
            "Restart browser",
            hint,
            None,
            error,
            button.into_any_element(),
        ))
    }

    fn address_prefixes(&self) -> AnyElement {
        card()
            .child(
                self.mark_row(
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
}

pub(crate) fn text_field(input: &Entity<InputState>) -> Input {
    Input::new(input)
        .small()
        .bg(theme::BG)
        .border_color(theme::LINE)
        .rounded(theme::RADIUS_SM)
}

pub(crate) fn card() -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .rounded(theme::RADIUS_MD)
        .border_1()
        .border_color(theme::LINE)
        .bg(theme::BG)
}

pub(crate) fn problem(message: String) -> AnyElement {
    card()
        .px(theme::ui(14.))
        .py(theme::ui(12.))
        .text_color(theme::NEGATIVE)
        .child(message)
        .into_any_element()
}

/// A label and its notes on the left, the control on the right.
pub(crate) fn setting_row(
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
        // A flex box, so that a control wider than the row shrinks with it.
        .child(div().flex().flex_shrink_0().max_w_full().child(control))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, rc::Rc};

    use clast_browser_sdk::settings::Source;
    use gpui::{Keystroke, Modifiers, TestAppContext, VisualTestContext, point};
    use gpui_component::Root;

    use super::*;

    /// A window with every section.
    pub(super) const OFFER: Offer = Offer {
        sections: &Section::ALL,
        without: &[],
        engines: &["automatic", "chromium"],
        describe: Section::description,
        size_hint: Some(model::SIZE_HINT),
        restarts: true,
        // A moving preview would never let a test come to rest.
        reduce_motion: || true,
    };

    /// A window that only places the view, as each system's window does.
    struct Host(Entity<SettingsView>);

    impl Render for Host {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let height = window.viewport_size().height;
            let (nav, search, page) = self.0.update(cx, |view, cx| {
                (
                    view.nav(false, cx).into_any_element(),
                    view.search_field(),
                    view.page(Own::default(), height, cx),
                )
            });
            div()
                .size_full()
                .flex()
                .child(div().w(px(200.)).flex().flex_col().child(search).child(nav))
                .child(div().relative().flex_1().child(page))
        }
    }

    type Events = Rc<RefCell<Vec<SettingsEvent>>>;

    fn open_with_events<'a>(
        offer: Offer,
        dir: &Path,
        cx: &'a mut TestAppContext,
    ) -> (Entity<SettingsView>, Events, &'a mut VisualTestContext) {
        cx.update(crate::ui::init);
        let events = Events::default();
        let heard = events.clone();
        let mut opened = None;
        let dir = dir.to_owned();
        let (_, window) = cx.add_window_view(|window, cx| {
            let focus = cx.focus_handle();
            let view = cx.new(|cx| SettingsView::new(dir, offer, focus, window, cx));
            cx.subscribe(&view, move |_, _, event: &SettingsEvent, _| {
                heard.borrow_mut().push(*event);
            })
            .detach();
            opened = Some(view.clone());
            let host = cx.new(|cx| {
                cx.observe(&view, |_, _, cx| cx.notify()).detach();
                Host(view)
            });
            Root::new(host, window, cx)
        });
        window.simulate_resize(gpui::size(px(1000.), px(900.)));
        (opened.unwrap(), events, window)
    }

    pub(super) fn open<'a>(
        offer: Offer,
        dir: &Path,
        cx: &'a mut TestAppContext,
    ) -> (Entity<SettingsView>, &'a mut VisualTestContext) {
        let (view, _, cx) = open_with_events(offer, dir, cx);
        (view, cx)
    }

    fn press(cx: &mut VisualTestContext, keys: &'static str) {
        cx.simulate_event(gpui::KeyDownEvent {
            keystroke: Keystroke::parse(keys).unwrap(),
            is_held: false,
            prefer_character_input: false,
        });
        cx.run_until_parked();
    }

    /// Types `text` in the field of `key` and presses Enter.
    fn enter(view: &Entity<SettingsView>, key: Key, text: &str, cx: &mut VisualTestContext) {
        let input = view.read_with(cx, |view, _| view.inputs[key.name()].clone());
        input.update_in(cx, |input, window, cx| {
            input.focus(window, cx);
            input.set_value("", window, cx);
            input.insert(text.to_owned(), window, cx);
        });
        cx.run_until_parked();
        press(cx, "enter");
    }

    /// #412: the ports' field adds to the list and empties; a refused entry
    /// stays in it with the reason, until it is emptied.
    #[gpui::test]
    fn the_ports_field_adds_to_the_list(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (view, cx) = open(OFFER, dir.path(), cx);
        let key = Key::PortRange;
        view.update(cx, |view, cx| view.open(Section::NewTab, cx));
        // The list, the field, the refusal.
        let seen = |cx: &mut VisualTestContext| {
            view.read_with(cx, |view, cx| {
                (
                    view.value(key).unwrap().to_owned(),
                    view.inputs[key.name()].read(cx).value().to_string(),
                    view.error(key.name()).cloned(),
                )
            })
        };
        assert_eq!(seen(cx).1, "");
        let listed = "3000-9999, 80".to_owned();
        enter(&view, key, "80", cx);
        assert_eq!(seen(cx), (listed.clone(), String::new(), None));
        enter(&view, key, "99999", cx);
        let (value, field, refused) = seen(cx);
        assert_eq!((&value, field.as_str()), (&listed, "99999"));
        assert!(refused.unwrap().contains("from 1 to 65535"));
        enter(&view, key, " ", cx);
        assert_eq!(seen(cx), (listed, String::new(), None));
    }

    /// The file takes a good value and the window hears of it; a bad one
    /// stays in the field with the reason.
    #[gpui::test]
    fn a_field_saves_its_value_or_says_why_not(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (view, events, cx) = open_with_events(OFFER, dir.path(), cx);
        let saved = || {
            let file = service::File::read(dir.path()).unwrap();
            file.get(Key::MaxLoaded).map(str::to_owned)
        };
        enter(&view, Key::MaxLoaded, "4", cx);
        assert_eq!(saved().as_deref(), Some("4"));
        assert_eq!(events.take(), [SettingsEvent::Saved]);

        enter(&view, Key::MaxLoaded, "many", cx);
        assert_eq!(saved().as_deref(), Some("4"));
        assert!(events.take().is_empty());
        view.read_with(cx, |view, cx| {
            assert!(view.error(Key::MaxLoaded.name()).is_some());
            assert_eq!(view.inputs[Key::MaxLoaded.name()].read(cx).value(), "many");
        });

        // An edit by hand shows, but not over what is being typed.
        service::set(dir.path(), Key::MaxLoaded.name(), "6").unwrap();
        service::set(dir.path(), Key::FreezeAfter.name(), "45s").unwrap();
        cx.executor().advance_clock(POLL * 2);
        cx.run_until_parked();
        view.read_with(cx, |view, cx| {
            let text = |key: Key| view.inputs[key.name()].read(cx).value().to_string();
            assert_eq!(text(Key::MaxLoaded), "many");
            assert_eq!(text(Key::FreezeAfter), "45s");
        });
    }

    #[gpui::test]
    fn what_was_typed_is_saved_when_the_window_goes_on(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (view, events, cx) = open_with_events(OFFER, dir.path(), cx);
        let input = view.read_with(cx, |view, _| view.inputs[Key::MaxLoaded.name()].clone());
        let type_in = |text: &'static str, cx: &mut VisualTestContext| {
            input.update_in(cx, |input, window, cx| {
                input.set_value("", window, cx);
                input.insert(text.to_owned(), window, cx);
            });
            cx.run_until_parked();
        };
        let save = |cx: &mut VisualTestContext| {
            let saved = view.update_in(cx, |view, window, cx| view.save_typed(window, cx));
            let file = service::File::read(dir.path()).unwrap();
            (saved, file.get(Key::MaxLoaded).map(str::to_owned))
        };
        type_in("4", cx);
        assert!(!service::path(dir.path()).exists());
        assert_eq!(save(cx), (true, Some("4".to_owned())));
        assert_eq!(save(cx), (true, Some("4".to_owned())));
        assert_eq!(events.take(), [SettingsEvent::Saved], "once");

        type_in("many", cx);
        assert_eq!(save(cx), (false, Some("4".to_owned())));
        type_in("5", cx);
        assert_eq!(save(cx), (true, Some("5".to_owned())), "corrected");
        type_in("many", cx);
        assert_eq!(save(cx), (false, Some("5".to_owned())), "a new edit");

        // The file breaks before and after the field gets the focus: none is
        // drawn that could swallow the keys.
        type_in("lots", cx);
        std::fs::write(service::path(dir.path()), "[tabs").unwrap();
        view.update_in(cx, |view, window, cx| {
            assert!(view.rows.is_ok() && !view.save_typed(window, cx));
            assert!(input.focus_handle(cx).is_focused(window));
        });
        cx.executor().advance_clock(POLL * 2);
        cx.run_until_parked();
        type_in("few", cx);
        view.update_in(cx, |view, window, cx| {
            assert!(view.rows.is_err() && view.focus.is_focused(window));
            view.save_typed(window, cx);
            assert!(view.focus.is_focused(window));
        });
    }

    /// #691: the limits on new sessions are in Sessions. Each row says that
    /// it needs a restart, and what the service uses until then.
    #[gpui::test]
    fn session_limits_wait_for_a_restart(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (view, cx) = open(OFFER, dir.path(), cx);
        view.update(cx, |view, cx| view.open(Section::Sessions, cx));
        for (key, text) in [(Key::MaxSessions, "4"), (Key::MaxMemory, "4GiB")] {
            assert!(Section::Sessions.keys().contains(&key));
            assert_eq!(model::applies(key), "needs a restart");
            enter(&view, key, text, cx);
            let file = service::File::read(dir.path()).unwrap();
            assert_eq!(file.get(key), Some(text));
            let running = [Setting {
                key: key.name().into(),
                value: "off".into(),
                source: Source::Default,
            }];
            let rows = model::service_rows(dir.path(), Some(&running)).unwrap();
            let row = rows.iter().find(|row| row.key == key).unwrap();
            assert_eq!(
                row.pending.as_deref(),
                Some("Applies when the service restarts; it uses off now")
            );
        }
    }

    /// Two values are refused, one as the person went on to the other
    /// section, and a search hides both. Each shows once, with its field
    /// focused; then nothing holds the window back.
    #[gpui::test]
    fn each_refusal_shows_once_before_the_window_goes_on(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (view, cx) = open(OFFER, dir.path(), cx);
        cx.update(|window, _| window.activate_window());
        let field = |key: Key, cx: &mut VisualTestContext| {
            view.read_with(cx, |view, _| view.inputs[key.name()].clone())
        };
        for (section, key, text) in [
            (Section::Tabs, Key::MaxLoaded, "many"),
            (Section::Service, Key::ServiceExitIdleAfter, "later"),
        ] {
            view.update(cx, |view, cx| view.open(section, cx));
            field(key, cx).update_in(cx, |input, window, cx| {
                input.focus(window, cx);
                input.set_value("", window, cx);
                input.insert(text.to_owned(), window, cx);
            });
            cx.run_until_parked();
            cx.update(|window, cx| window.blur(cx));
            cx.run_until_parked();
            assert!(view.read_with(cx, |view, _| view.error(key.name()).is_some()));
        }
        let search = view.read_with(cx, |view, _| view.search.clone());
        search.update_in(cx, |input, window, cx| {
            input.insert("journal".to_owned(), window, cx);
        });
        let save = |cx: &mut VisualTestContext| {
            let saved = view.update_in(cx, |view, window, cx| view.save_typed(window, cx));
            cx.run_until_parked();
            saved
        };
        for (section, key) in [
            (Section::Tabs, Key::MaxLoaded),
            (Section::Service, Key::ServiceExitIdleAfter),
        ] {
            assert!(!save(cx), "{key:?}");
            view.read_with(cx, |view, cx| {
                assert!(!view.searching(cx));
                assert_eq!(view.marked(), Some((section, Target::Key(key))));
            });
            let input = field(key, cx);
            assert!(cx.update(|window, cx| input.focus_handle(cx).is_focused(window)));
        }
        assert!(save(cx), "both were shown");
    }

    /// A value the service does not run with yet waits for a restart, which
    /// only a window that can do one offers.
    #[gpui::test]
    fn a_waiting_value_says_so_and_offers_the_restart(cx: &mut TestAppContext) {
        for restarts in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            service::set(dir.path(), Key::MaxLoaded.name(), "4").unwrap();
            let offer = Offer { restarts, ..OFFER };
            let (view, cx) = open(offer, dir.path(), cx);
            let running = vec![Setting {
                key: Key::MaxLoaded.name().into(),
                value: "off".into(),
                source: Source::Default,
            }];
            view.update_in(cx, |view, window, cx| {
                view.show_running(Some(running), window, cx);
                let row = view.row(Key::MaxLoaded).unwrap();
                assert!(row.pending.as_ref().unwrap().contains("it uses off now"));
                let rows = view.rows.clone().unwrap();
                assert_eq!(view.restart_row(&rows, cx).is_some(), restarts);
                view.show_running(None, window, cx);
                assert!(view.row(Key::MaxLoaded).unwrap().pending.is_none());
            });
        }
    }

    /// What does nothing on a system is neither listed nor found there.
    #[gpui::test]
    fn a_window_lists_and_finds_only_what_it_offers(cx: &mut TestAppContext) {
        let offer = Offer {
            sections: &[Section::Tabs, Section::Agents, Section::Service],
            without: &[
                Target::Key(Key::PersonalEngine),
                Target::Login,
                Target::AgentApps,
            ],
            ..OFFER
        };
        let dir = tempfile::tempdir().unwrap();
        service::set(dir.path(), Key::AgentEngine.name(), "webkit").unwrap();
        let (view, events, cx) = open_with_events(offer, dir.path(), cx);
        assert!(cx.debug_bounds("settings-Tabs").is_some());
        assert!(cx.debug_bounds("settings-Passwords").is_none());
        view.read_with(cx, |view, _| {
            let titles = |text: &str| -> Vec<_> {
                let hits = view.offer.find(text).into_iter();
                hits.map(|entry| entry.title.clone()).collect()
            };
            assert_eq!(titles("agent engine"), ["New agent workspace engine"]);
            assert!(titles("personal").is_empty());
            assert!(titles("start at login").is_empty());
            assert!(titles("frost").is_empty());
            assert!(titles("claude").is_empty());
            let shown: Vec<_> = view.offer.keys(Section::Tabs).collect();
            assert!(!shown.contains(&Key::PersonalEngine));
            assert_eq!(shown.len(), Section::Tabs.keys().len() - 1);
        });

        let row = cx.debug_bounds("settings-Service").unwrap();
        cx.simulate_click(row.center(), Modifiers::none());
        assert_eq!(events.take(), [SettingsEvent::Opened(Section::Service)]);
    }

    #[gpui::test]
    fn an_interface_size_applies_and_is_saved_or_says_why_not(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        std::fs::create_dir(&state).unwrap();
        let (view, cx) = open(OFFER, &state, cx);
        view.update(cx, |view, cx| view.open(Section::Appearance, cx));
        cx.run_until_parked();
        let choose = |selector, cx: &mut VisualTestContext| {
            let button = cx.debug_bounds(selector).expect(selector);
            cx.simulate_click(button.center(), Modifiers::none());
            cx.run_until_parked();
        };
        choose("interface-size-150", cx);
        assert_eq!(theme::interface_size(), 150);
        assert_eq!(crate::interface_size(&state), 150);
        assert_eq!(
            view.read_with(cx, |view, _| view.error(SIZE).cloned()),
            None
        );

        // The choice holds for this run even when it cannot be kept.
        std::fs::remove_dir_all(&state).unwrap();
        choose("interface-size-80", cx);
        assert_eq!(theme::interface_size(), 80);
        let error = view.read_with(cx, |view, _| view.error(SIZE).cloned());
        assert!(error.unwrap().starts_with("Could not save"));

        std::fs::create_dir(&state).unwrap();
        choose("interface-size-100", cx);
        assert_eq!(crate::interface_size(&state), 100);
        assert_eq!(
            view.read_with(cx, |view, _| view.error(SIZE).cloned()),
            None
        );
    }

    #[gpui::test]
    fn a_field_stays_inside_its_card(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (view, cx) = open(OFFER, dir.path(), cx);
        for section in Section::ALL {
            view.update(cx, |view, cx| view.open(section, cx));
            let fields: Vec<_> = view.read_with(cx, |view, _| {
                let keys = OFFER.keys(section);
                keys.filter(|key| view.inputs.contains_key(key.name()))
                    .collect()
            });
            for key in fields {
                let selector: &'static str = format!("field-{}", key.name()).leak();
                cx.simulate_resize(gpui::size(px(1000.), px(900.)));
                for percent in [100, 150] {
                    cx.update(|_, cx| theme::set_interface_size(percent, cx));
                    cx.run_until_parked();
                    let wide = cx.debug_bounds(selector).expect(selector);
                    assert_eq!(wide.size.width, theme::ui(CONTROL_WIDTH), "{selector}");
                }

                // The room the page has in the smallest window of Linux and
                // Windows, beside this window's list of 200 points.
                let width = px(200. + 330.);
                cx.simulate_resize(gpui::size(width, px(900.)));
                cx.run_until_parked();
                let narrow = cx.debug_bounds(selector).expect(selector);
                let edge = width - theme::ui(28. + 14.);
                assert!(narrow.right() <= edge, "{selector}: {narrow:?}, {edge:?}");
                assert!(narrow.size.width > px(150.), "{selector}: {narrow:?}");
            }
        }
        cx.update(|_, cx| theme::set_interface_size(100, cx));
    }

    fn search(view: &Entity<SettingsView>, text: &str, cx: &mut VisualTestContext) {
        let search = view.read_with(cx, |view, _| view.search.clone());
        search.update_in(cx, |input, window, cx| {
            input.focus(window, cx);
            input.insert(text.to_owned(), window, cx);
        });
        cx.run_until_parked();
    }

    #[gpui::test]
    fn a_found_row_stays_in_view_while_the_rows_above_it_grow(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (view, cx) = open(OFFER, dir.path(), cx);
        cx.simulate_resize(gpui::size(px(530.), px(200.)));
        let report = |hint: &str| crate::agents::Report {
            agent: crate::agents::Agent::Claude,
            status: crate::agents::Status::Unknown(hint.to_owned()),
            link: PathBuf::new(),
            link_ready: false,
            build: None,
        };
        let read = |reports: Vec<_>, cx: &mut VisualTestContext| {
            let agents = view.read_with(cx, |view, _| view.agents.clone());
            agents.update(cx, |agents, cx| {
                agents.set_reports(reports);
                cx.notify();
            });
            cx.run_until_parked();
            let top = cx.debug_bounds("marked-setting").unwrap().top();
            (top, view.read_with(cx, |view, _| view.scroll.offset().y))
        };

        search(&view, "frames", cx);
        press(cx, "enter");
        let (top, before) = read(vec![report("short")], cx);
        assert!(top.abs() < px(1.), "{top:?}");
        let (top, after) = read(vec![report(&"long ".repeat(200)); 3], cx);
        assert!(after < before - px(200.), "{before:?} {after:?}");
        assert!(top.abs() < px(1.), "{top:?}");

        // Nor does a window that had room for the whole page lose the row.
        let resize = |height, cx: &mut VisualTestContext| {
            cx.simulate_resize(gpui::size(px(530.), px(height)));
            cx.run_until_parked();
            view.read_with(cx, |view, _| view.scroll.offset().y)
        };
        assert_eq!(resize(20_000., cx), px(0.));
        assert_eq!(resize(200., cx), after);

        // A person who scrolled stays where they are, also at the same place.
        for by in [50., -50.] {
            cx.simulate_event(gpui::ScrollEvent {
                position: point(px(400.), px(100.)),
                delta: gpui::ScrollDelta::Pixels(point(px(0.), px(by))),
                ..Default::default()
            });
            cx.run_until_parked();
        }
        let (_, still) = read(vec![report(&"long ".repeat(400)); 3], cx);
        assert_eq!(still, after);
    }

    #[gpui::test]
    fn a_long_result_of_a_search_wraps(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (view, cx) = open(OFFER, dir.path(), cx);
        cx.update(|_, cx| theme::set_interface_size(150, cx));
        search(&view, "frames", cx);
        let one_line = cx.debug_bounds("settings-result-0").unwrap().size.height;
        cx.simulate_resize(gpui::size(px(480.), px(900.)));
        cx.run_until_parked();
        let title = cx.debug_bounds("settings-result-0").unwrap();
        assert!(title.size.height > one_line, "{title:?}");
        assert!(title.right() <= px(480.) - theme::ui(28.), "{title:?}");
        let next = cx.debug_bounds("settings-result-1").unwrap();
        assert!(title.bottom() <= next.top(), "{title:?} {next:?}");
        cx.update(|_, cx| theme::set_interface_size(100, cx));
    }

    /// Only a window that offers the agent apps reads the agents.
    #[gpui::test]
    fn the_agents_are_read_when_their_section_opens(cx: &mut TestAppContext) {
        for offered in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let without: &[Target] = if offered { &[] } else { &[Target::AgentApps] };
            let (view, cx) = open(Offer { without, ..OFFER }, dir.path(), cx);
            let read = |cx: &mut VisualTestContext| {
                cx.run_until_parked();
                view.read_with(cx, |view, cx| view.agents.read(cx).reports().is_some())
            };
            assert!(!read(cx));
            view.update(cx, |view, cx| view.open(Section::Agents, cx));
            assert_eq!(read(cx), offered);
        }
    }

    /// Settings can close, and open again, while an agent's CLI runs.
    #[gpui::test]
    fn a_change_of_an_agent_goes_on_without_its_view(cx: &mut TestAppContext) {
        use crate::agents::{Action, Agent};

        let dir = tempfile::tempdir().unwrap();
        let (view, cx) = open(OFFER, dir.path(), cx);
        view.update(cx, |view, cx| {
            view.change_agent(Agent::Claude, Action::Connect, cx);
        });
        let apps = cx.update(|window, cx| {
            let focus = cx.focus_handle();
            let again = cx.new(|cx| SettingsView::new(dir.path().into(), OFFER, focus, window, cx));
            again.update(cx, |view, cx| view.read_agents(cx));
            again.read(cx).agents.clone()
        });
        assert!(
            apps.read_with(cx, |apps, _| apps.reports().is_none()),
            "it runs"
        );
        cx.update(|window, _| window.remove_window());
        drop(view);
        cx.run_until_parked();
        apps.read_with(cx, |apps, _| {
            assert!(apps.reports().is_some());
            let error = apps.error().unwrap();
            assert!(error.contains("Claude Code is not installed"), "{error}");
        });
    }

    /// Enter in the search opens the best hit's section and marks its row,
    /// until the next click.
    #[gpui::test]
    fn a_search_jumps_to_the_row_and_marks_it(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (view, events, cx) = open_with_events(OFFER, dir.path(), cx);
        let search = view.read_with(cx, |view, _| view.search.clone());
        search.update_in(cx, |input, window, cx| {
            input.focus(window, cx);
            input.insert("most loaded".to_owned(), window, cx);
        });
        cx.run_until_parked();
        assert!(view.read_with(cx, |view, cx| view.searching(cx)));
        press(cx, "enter");
        let target = Target::Key(Key::MaxLoaded);
        view.read_with(cx, |view, cx| {
            assert!(!view.searching(cx));
            assert_eq!(view.marked(), Some((Section::Tabs, target)));
        });
        assert_eq!(events.take(), [SettingsEvent::Opened(Section::Tabs)]);
        cx.simulate_click(point(px(600.), px(850.)), Modifiers::none());
        assert_eq!(view.read_with(cx, |view, _| view.marked()), None);
    }
}
