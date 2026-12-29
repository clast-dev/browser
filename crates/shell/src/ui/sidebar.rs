//! The sidebar around every page: the person's tabs, the agents' sessions on
//! this computer and under them the servers with theirs, and the way to the
//! window's other screens.
//!
//! The window gives the lists separate foldable sections or one scrolling
//! page. Only the latter opens beside the rail, over the page.

use clast_browser_sdk::{Tab, Usage};
use gpui::{
    App, ClickEvent, Context, Div, Entity, EventEmitter, FocusHandle, KeyDownEvent, Modifiers,
    MouseDownEvent, Pixels, ScrollHandle, SharedString, Stateful, Subscription, WeakEntity, Window,
    deferred, div, prelude::*,
};
use gpui_component::{
    Disableable as _, Icon, Selectable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
};
use gpui_kit_assets::IconName;

use super::servers::{Chosen, ServerId, ServerTab, Servers, ServersEvent, ServersView};
use super::sessions::{GIVES_WAY, Hint, Layout, NamedTab, SessionsEvent, SessionsView, neighbor};
use super::settings::SettingsView;
use super::tabs::{
    ROW_HEIGHT, SECTION_HEIGHT, TabItem, TabsEvent, TabsFacts, TabsView, section_header,
};
use super::{frame, scrollbar, theme};
use crate::sessions::{Change, SessionKey};

pub(crate) const WIDTH: f32 = 200.;
/// In a narrow window.
pub(crate) const RAIL: f32 = 52.;
/// The list beside the rail, where the window has the room.
const PANEL: f32 = 260.;
/// The height of the line at the top, in line with the window's toolbar.
const TOP: f32 = 44.;
/// The height of the name over this computer's sessions.
const HEADING: f32 = 28.;

/// What the keys chose in the list.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Selected {
    /// A session on this computer.
    Here(SessionKey),
    /// A server, or a session on it.
    There(Chosen),
}

/// What the person asked the view's window for.
pub(crate) enum SidebarEvent {
    Home,
    Tabs(TabsEvent),
    Watch {
        session: SessionKey,
        tab: Tab,
    },
    WatchOnServer(Box<ServerTab>),
    /// Ask this computer's service for this.
    Ask(Change),
    /// Keys opened it, or the pointer.
    History {
        by_keys: bool,
    },
    Usage,
    Settings,
    /// The keys have nothing more to do in the list.
    Left,
}

/// The agent's tab on show.
pub(crate) struct Watched {
    /// `None` for this computer.
    pub server: Option<ServerId>,
    pub session: String,
    /// When the session was made, once known.
    pub made: Option<u64>,
    pub tab: Tab,
    /// All tabs of the session, once their names are known.
    pub tabs: Vec<NamedTab>,
}

/// The screen in the place of every page.
#[derive(Clone, Default)]
pub(crate) enum OpenScreen {
    #[default]
    None,
    /// The sidebar lists its sections in place of the tabs and sessions, once
    /// it has them.
    Settings {
        sections: Option<WeakEntity<SettingsView>>,
        /// Where closing it leads, for the person.
        back: &'static str,
    },
    History,
    Usage,
}

#[derive(Clone, Default)]
pub(crate) struct SidebarFacts {
    /// A tab that the person asked for is on its way, one at a time.
    pub opening: bool,
    /// The start page is on show, and no tab.
    pub home: bool,
    /// The window has settings to change.
    pub settings: bool,
    pub narrow: bool,
    /// The width of the window.
    pub window: Pixels,
    pub screen: OpenScreen,
}

/// The frame around the lists. The window keeps the tab actions.
pub(crate) struct SidebarView {
    pub tabs: Entity<TabsView>,
    _events: Subscription,
}

/// Separate, foldable lists under a draggable title instead of one scrolling page.
pub(crate) struct Sections {
    pub title: Stateful<Div>,
    pub resize: Option<gpui::AnyElement>,
    pub update: Option<Stateful<Div>>,
    pub hint: Hint,
    pub settings_key: &'static str,
    pub height: Option<Pixels>,
    pub screen: OpenScreen,
    pub home: bool,
    pub tabs: TabsFacts,
    pub sessions: Entity<SessionsView>,
    pub servers: Option<Entity<ServersView>>,
    pub open: bool,
    pub nothing: &'static str,
    pub watched: Option<(String, Tab)>,
    pub remote: Option<(ServerId, String, Tab)>,
    pub usage: Option<Usage>,
}

impl SidebarView {
    pub fn new(tabs: Entity<TabsView>, events: Subscription) -> Self {
        Self {
            tabs,
            _events: events,
        }
    }

    pub fn scroll_to_tab(&self, place: usize, cx: &gpui::App) {
        self.tabs.read(cx).scroll_to_item(place);
    }

    fn frame(width: Pixels) -> Div {
        div()
            .debug_selector(|| "sidebar".into())
            .relative()
            .flex_shrink_0()
            .w(width)
            .h_full()
            .flex()
            .flex_col()
            .border_r_1()
            .border_color(theme::LINE)
    }

    fn home(narrow: bool, selected: bool) -> Button {
        entry(narrow, "home-entry", "Home", IconName::House).selected(selected)
    }

    fn body(
        &self,
        frame: Div,
        screen: &OpenScreen,
        layout: Layout,
        narrow: bool,
        rows: usize,
        cx: &mut App,
    ) -> Div {
        if let OpenScreen::Settings { sections, .. } = screen {
            let column = || div().flex_1().min_h_0().flex().flex_col();
            let nav = sections.as_ref().and_then(WeakEntity::upgrade).map(|view| {
                view.update(cx, |view, cx| {
                    let nav = view.nav(narrow, cx);
                    if layout == Layout::Section {
                        return nav.into_any_element();
                    }
                    column()
                        .relative()
                        .child(nav)
                        .child(scrollbar(view.nav_scroll.clone()))
                        .into_any_element()
                })
            });
            let title = section_header("SETTINGS", narrow);
            return match layout {
                Layout::Section => frame.child(title).children(nav),
                Layout::Page => {
                    frame.child(column().children((!narrow).then_some(title)).children(nav))
                }
            };
        }
        // In a low window the sessions give way first, and up to three tabs
        // only once those have.
        let kept = rows.min(3) as f32 * (ROW_HEIGHT + 2.);
        frame.child(
            div()
                .flex_grow_1()
                .flex_basis(theme::ui(SECTION_HEIGHT + kept))
                .min_h(theme::ui(SECTION_HEIGHT))
                .flex()
                .flex_col()
                .child(self.tabs.clone()),
        )
    }

    pub fn sections(
        &self,
        facts: Sections,
        home: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
        settings: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
        cx: &mut App,
    ) -> Stateful<Div> {
        let narrow = facts.tabs.collapsed;
        let hinted = |id: &'static str, label: SharedString, button: Button| {
            let hint = facts.hint.clone();
            div()
                .id(id)
                .flex_shrink_0()
                .tooltip(move |window, cx| hint(&label, None, window, cx))
                .child(button)
        };
        let mut frame = Self::frame(gpui::px(facts.tabs.width)).child(facts.title);
        let (label, icon) = match facts.screen {
            OpenScreen::Settings { back, .. } => (back, IconName::ArrowLeft),
            _ => {
                let button = Self::home(narrow, facts.home)
                    .disabled(!facts.tabs.can_act)
                    .on_click(home);
                frame = frame.child(hinted("home-entry-hint", "Home".into(), button));
                ("Settings", IconName::Settings)
            }
        };
        let rows = facts.tabs.rows.len();
        frame = self.body(frame, &facts.screen, Layout::Section, narrow, rows, cx);
        if !matches!(facts.screen, OpenScreen::Settings { .. }) {
            let acts = facts.tabs.can_act;
            self.tabs.update(cx, |view, _| view.set_facts(facts.tabs));
            if !narrow {
                // The most that the sessions here, or those on servers, take,
                // which leaves room for tabs in a low window. Where the two
                // together do not, they shrink.
                let height = |most| {
                    let most = theme::ui(most);
                    facts.height.map_or(most, |height| most.min(height * 0.35))
                };
                facts.sessions.update(cx, |view, _| {
                    view.open = facts.open;
                    view.acts = acts;
                    view.nothing = facts.nothing.into();
                    view.watched = facts.watched;
                    view.max_height = height(super::sessions::SECTION_HEIGHT);
                    view.hint = facts.hint.clone();
                });
                frame = frame.child(facts.sessions);
                if let Some(servers) = facts.servers.filter(|view| !view.read(cx).is_empty(cx)) {
                    servers.update(cx, |view, _| {
                        view.watched = facts.remote;
                        // Room for two servers.
                        view.max_height = height(1.5 * super::sessions::SECTION_HEIGHT);
                        view.hint = facts.hint.clone();
                    });
                    frame = frame.child(servers);
                }
            }
        }
        let button = footer_button("settings", label, narrow)
            .icon(icon)
            .on_click(settings);
        let tooltip = format!("{label} ({})", facts.settings_key);
        let button = hinted("settings-hint", tooltip.into(), button)
            .debug_selector(|| "settings-entry".to_owned());
        frame
            .id("sidebar")
            .child(usage_footer(facts.usage.as_ref(), narrow, facts.hint))
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .flex_col()
                    .gap(theme::ui(4.))
                    .px(theme::ui(6.))
                    .py(theme::ui(2.))
                    .border_t_1()
                    .border_color(theme::LINE)
                    .children(facts.update)
                    .child(button),
            )
            .children(facts.resize)
    }
}

pub(crate) fn footer_button(id: &'static str, label: &'static str, narrow: bool) -> Button {
    Button::new(id)
        .ghost()
        .w_full()
        .h(theme::ui(32.))
        .rounded(theme::RADIUS_SM)
        .accessibility_label(label)
        .when(!narrow, |button| button.justify_start().label(label))
}

fn usage_footer(usage: Option<&Usage>, narrow: bool, hint: Hint) -> impl IntoElement + use<> {
    div()
        .id("usage")
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap_2()
        .h(theme::ui(32.))
        .px(theme::ui(10.))
        .border_t_1()
        .border_color(theme::LINE)
        .text_size(theme::ui(theme::TEXT_XS))
        .text_color(theme::FG_3)
        .whitespace_nowrap()
        .overflow_hidden()
        .when(narrow, |footer| footer.justify_center())
        .when_some(usage, |footer, usage| {
            let label = crate::usage_label(usage);
            let text = if narrow {
                usage.loaded_tabs.to_string()
            } else {
                label.clone()
            };
            footer
                .child(
                    div()
                        .debug_selector(|| "usage-dot".to_owned())
                        .size(theme::ui(6.))
                        .flex_shrink_0()
                        .rounded_full()
                        .bg(theme::POSITIVE),
                )
                .child(text)
                .tooltip(move |window, cx| hint(&label, None, window, cx))
        })
}

fn entry(narrow: bool, id: &'static str, label: &'static str, icon: IconName) -> Button {
    Button::new(id)
        .ghost()
        .small()
        .w_full()
        .icon(icon)
        .when(!narrow, |button| button.label(label))
        .accessibility_label(label)
}

/// A single scrolling list with keyboard navigation and a panel beside the rail.
pub(crate) struct PageSidebar {
    /// Of the list with the sessions and the servers.
    focus: FocusHandle,
    sidebar: SidebarView,
    sessions: Entity<SessionsView>,
    servers: Entity<ServersView>,
    /// Scrolls the sessions here and the servers together.
    scroll: ScrollHandle,
    hint: Hint,
    facts: SidebarFacts,
    /// How many tabs the person has.
    rows: usize,
    /// An agent's tab is on show.
    watching: bool,
    /// The list is open beside the rail.
    panel: bool,
    /// Of all in it, not of the list alone.
    panel_focus: FocusHandle,
    /// The window opened, and has yet to draw the list.
    is_news: bool,
    /// What to say in place of this computer's sessions.
    pub message: Option<SharedString>,
    /// Why the last change to one of them did not happen.
    pub refused: Option<SharedString>,
    _events: [Subscription; 3],
}

impl EventEmitter<SidebarEvent> for PageSidebar {}

impl PageSidebar {
    pub fn new(
        tabs: TabsView,
        servers: Entity<Servers>,
        hint: Hint,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let scroll = ScrollHandle::new();
        let tabs = cx.new(|_| tabs);
        let sessions = cx.new(|_| {
            let mut view = SessionsView::new(Layout::Page);
            view.scroll = scroll.clone();
            view.hint = hint.clone();
            view
        });
        let servers =
            cx.new(|cx| ServersView::for_page(servers, hint.clone(), scroll.clone(), None, cx));
        let panel_focus = cx.focus_handle();
        let tab_events = cx.subscribe(&tabs, |view, _, event, cx| {
            view.panel = false;
            cx.emit(SidebarEvent::Tabs(event.clone()));
        });
        let events = [
            cx.on_focus_out(&panel_focus, window, |_, _, window, cx| {
                // What had the keys may be gone alone, and the window finds
                // them another place. Another window can have them, too.
                cx.defer_in(window, |view, window, cx| {
                    if !view.panel_focus.contains_focused(window, cx) {
                        view.close_panel(cx);
                    }
                });
            }),
            cx.subscribe(&sessions, |view, _, event, cx| match event {
                // Only a section has the header with these.
                SessionsEvent::Toggle | SessionsEvent::AddServer => {}
                SessionsEvent::Watch { session, tab, .. } => {
                    view.panel = false;
                    let (session, tab) = (session.clone(), tab.clone());
                    cx.emit(SidebarEvent::Watch { session, tab });
                }
                SessionsEvent::Ask(change) => {
                    view.refused = None;
                    cx.emit(SidebarEvent::Ask(change.clone()));
                    cx.notify();
                }
            }),
            cx.subscribe_in(&servers, window, |view, _, event, window, cx| match event {
                ServersEvent::Watch(tab) => {
                    view.panel = false;
                    cx.emit(SidebarEvent::WatchOnServer(tab.clone()));
                }
                ServersEvent::Closed => {
                    view.focus.focus(window, cx);
                    // A server that was just added is chosen alone.
                    view.choose(view.selected(cx), cx);
                }
                // The list says itself what fails, and the window hears from
                // the servers when one goes.
                ServersEvent::Failed(_)
                | ServersEvent::Removed(_)
                | ServersEvent::TryAgain(_)
                | ServersEvent::Opened(_) => {}
            }),
        ];
        Self {
            focus: cx.focus_handle().tab_stop(true),
            sidebar: SidebarView::new(tabs, tab_events),
            sessions,
            servers,
            scroll,
            hint,
            facts: SidebarFacts::default(),
            rows: 0,
            watching: false,
            panel: false,
            panel_focus,
            is_news: false,
            message: Some("Connecting…".into()),
            refused: None,
            _events: events,
        }
    }

    /// Takes what only the window knows, before it draws the view.
    pub fn show(
        &mut self,
        rows: Vec<TabItem>,
        watched: Option<Watched>,
        facts: SidebarFacts,
        cx: &mut Context<Self>,
    ) {
        if std::mem::take(&mut self.is_news) && !facts.narrow {
            self.look_at_servers(cx);
        }
        self.rows = rows.len();
        self.watching = watched.is_some();
        let tabs = TabsFacts {
            rows,
            width: Self::width(facts.narrow).into(),
            collapsed: facts.narrow,
            can_act: !facts.opening,
            starting_chromium: facts.opening,
        };
        self.facts = facts;
        self.sidebar.tabs.update(cx, |view, _| view.set_facts(tabs));
        let (mut here, mut there, mut made, mut named) = (None, None, None, Vec::new());
        if let Some(on) = watched {
            (made, named) = (on.made, on.tabs);
            match on.server {
                Some(server) => there = Some((server, on.session, on.tab)),
                None => here = Some((on.session, on.tab)),
            }
        }
        self.sessions.update(cx, |view, _| {
            view.watched_tabs = named.clone();
            view.watched_made = made;
            view.watched = here;
        });
        self.servers.update(cx, |view, _| {
            view.watched_tabs = named;
            view.watched_made = made;
            view.watched = there;
        });
    }

    /// The width it takes from the page.
    pub fn width(narrow: bool) -> Pixels {
        theme::ui(if narrow { RAIL } else { WIDTH })
    }

    pub fn sessions(&self) -> &Entity<SessionsView> {
        &self.sessions
    }

    pub fn servers(&self) -> &Entity<ServersView> {
        &self.servers
    }

    /// Brings the person's tab at `place` into view.
    pub fn scroll_to_tab(&self, place: usize, cx: &gpui::App) {
        self.sidebar.scroll_to_tab(place, cx);
    }

    /// Gives the list the keys, and opens it where there is only the rail.
    pub fn enter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.facts.narrow && !self.panel {
            self.look_at_servers(cx);
        }
        self.panel = true;
        self.focus.focus(window, cx);
        cx.notify();
    }

    /// The window shows something else, or the keys are there now: the open
    /// list would hide where they are.
    pub fn close_panel(&mut self, cx: &mut Context<Self>) {
        if std::mem::take(&mut self.panel) {
            cx.notify();
        }
    }

    /// The person opened this window, and the list with it where it has the
    /// room. One that comes back from a screen is no news to them.
    pub fn opened(&mut self) {
        self.is_news = true;
    }

    /// The person opens the list: servers that failed are asked at once.
    fn look_at_servers(&self, cx: &gpui::App) {
        (self.servers.read(cx).servers().read(cx)).try_failed();
    }

    /// Whether the session is about to end, on `server` or on this computer.
    pub fn ends(&self, server: Option<ServerId>, session: &str, cx: &gpui::App) -> bool {
        match server {
            Some(server) => self.servers.read(cx).ends(server, session, cx),
            None => self.sessions.read(cx).ends(session),
        }
    }

    #[cfg(test)]
    pub fn has_keys(&self, window: &Window) -> bool {
        self.focus.is_focused(window)
    }

    pub fn selected(&self, cx: &gpui::App) -> Option<Selected> {
        let chosen = self.servers.read(cx).chosen().cloned();
        let here = || self.sessions.read(cx).selected.clone();
        (chosen.map(Selected::There)).or_else(|| here().map(Selected::Here))
    }

    /// Whether the person did nothing in the list since it opened on `server`.
    pub fn rests_on(&self, server: &Chosen, cx: &gpui::App) -> bool {
        self.servers.read(cx).rests_on(server, cx)
    }

    pub fn choose(&self, selected: Option<Selected>, cx: &mut Context<Self>) {
        let (here, there) = split(selected);
        (self.sessions).update(cx, |view, cx| view.choose(here, cx));
        (self.servers).update(cx, |servers, cx| servers.choose(there, cx));
    }

    /// What the keys can choose, in the order it shows.
    pub fn stops(&self, cx: &gpui::App) -> Vec<Selected> {
        let here = self.sessions.read(cx).stops(cx).into_iter();
        let there = self.servers.read(cx).stops(cx).into_iter();
        (here.map(Selected::Here))
            .chain(there.map(Selected::There))
            .collect()
    }

    /// Chooses the next or the previous of this computer's sessions, the
    /// servers and theirs, around the ends.
    fn step(&self, forward: bool, cx: &mut Context<Self>) {
        let mut stops = self.stops(cx);
        let at = self.selected(cx).and_then(|selected| {
            let place = |of: &Selected| stops.iter().position(|stop| stop == of);
            place(&selected).or_else(|| match selected {
                // A session that is gone leaves the keys at its server.
                Selected::There(Chosen { server, .. }) => place(&Selected::There(Chosen {
                    server,
                    session: None,
                })),
                Selected::Here(_) => None,
            })
        });
        if let Some(place) = neighbor(stops.len(), at, forward) {
            self.choose(Some(stops.swap_remove(place)), cx);
        }
    }

    /// Takes back what the person ended last, on whichever computer. Without
    /// one, as after they left the window and came back, it is the chosen
    /// session, or the only one that is about to end, of those that show.
    fn undo_last(&self, cx: &mut Context<Self>) {
        let mut views = vec![(&self.sessions, false)];
        views.extend(self.servers.read(cx).views(cx));
        let all = views.iter().map(|(view, _)| *view);
        let last = all.max_by_key(|view| view.read(cx).undo_until());
        let last = last.filter(|view| view.read(cx).undo_until().is_some());
        let shown = || views.iter().filter(|(_, folded)| !folded);
        let shown = || shown().map(|(view, _)| *view);
        let chosen = || shown().find(|view| view.read(cx).chosen_ends(cx));
        let only = || {
            let mut ending = shown().filter(|view| view.read(cx).ending() > 0);
            ending.next().filter(|_| ending.next().is_none())
        };
        let view = last.or_else(chosen).or_else(only).cloned();
        if let Some(view) = view {
            view.update(cx, |view, cx| view.undo_last(cx));
        }
    }

    fn add_server(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.servers
            .update(cx, |servers, cx| servers.open_form(window, cx));
    }

    /// The arrows choose a session or a server. Enter and Space watch the
    /// session or fold the server, Delete ends the one or removes the other,
    /// R revives the one or asks the other again, and P names the path on a
    /// server. Ctrl+Z takes the last end back and Ctrl+N adds a server.
    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        // What the form has no use for is not for the list either.
        let in_list = self.focus.is_focused(window);
        if self.servers.read(cx).is_asking() && !in_list {
            return;
        }
        let modifiers = event.keystroke.modifiers;
        let control = modifiers == Modifiers::control();
        let (sessions, servers) = (self.sessions.clone(), self.servers.clone());
        let there = matches!(self.selected(cx), Some(Selected::There(_)));
        match event.keystroke.key.as_str() {
            "down" => self.step(true, cx),
            "up" => self.step(false, cx),
            "h" | "u" | "z" | "n" if control && event.is_held => {}
            "n" if control => self.add_server(window, cx),
            "h" if control => cx.emit(SidebarEvent::History { by_keys: true }),
            "u" if control => cx.emit(SidebarEvent::Usage),
            "z" if control => self.undo_last(cx),
            // A click elsewhere took the keys from it.
            "escape" if servers.read(cx).is_asking() => {
                servers.update(cx, |view, cx| view.close_form(cx));
            }
            "escape" => self.leave(cx),
            // Else they press a button in the list.
            "enter" | "space" if event.is_held || !in_list => return,
            "delete" | "r" | "p" if event.is_held || modifiers.modified() => return,
            "enter" | "space" if there => servers.update(cx, |view, cx| view.open_chosen(cx)),
            "delete" if there => servers.update(cx, |view, cx| view.end_chosen(cx)),
            "r" if there => servers.update(cx, |view, cx| view.retry_chosen(cx)),
            "p" if there => {
                servers.update(cx, |view, cx| view.name_path_of_chosen(window, cx));
            }
            "enter" | "space" => sessions.update(cx, |view, cx| view.watch_selected(cx)),
            "delete" => sessions.update(cx, |view, cx| view.end_selected(cx)),
            "r" => sessions.update(cx, |view, cx| view.revive_selected(cx)),
            _ => return,
        }
        cx.stop_propagation();
    }

    fn leave(&mut self, cx: &mut Context<Self>) {
        self.panel = false;
        cx.emit(SidebarEvent::Left);
        cx.notify();
    }

    /// Whether an agent waits for the person, on whichever computer.
    fn needs_you(&self, cx: &gpui::App) -> bool {
        let mut there = self.servers.read(cx).views(cx).map(|(view, _)| view);
        self.sessions.read(cx).needs_you(cx) || there.any(|view| view.read(cx).needs_you(cx))
    }

    /// This computer's sessions, or why there are none, and the servers.
    fn page(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let named = !self.servers.read(cx).is_empty(cx);
        let above = theme::ui(if named { HEADING } else { 0. });
        self.sessions.update(cx, |view, _| view.above = above);
        let heading = named.then(|| {
            div()
                .flex_none()
                .h(theme::ui(HEADING))
                .px(theme::ui(10.))
                .flex()
                .items_center()
                .text_size(theme::ui(theme::TEXT_XS))
                .text_color(theme::FG_2)
                .child("This computer")
        });
        let here = match &self.message {
            Some(message) => line(message)
                .debug_selector(|| "no-sessions-here".to_owned())
                .text_color(theme::FG_3)
                .into_any_element(),
            None => self.sessions.clone().into_any_element(),
        };
        div()
            .relative()
            .flex()
            .flex_col()
            // Room for a row under what waits for an answer.
            .min_h(theme::ui(60.))
            .child(
                div()
                    .id("page")
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .children(heading)
                    .child(here)
                    .when(named, |page| page.child(self.servers.clone())),
            )
            .child(scrollbar(self.scroll.clone()))
    }

    /// The sessions and the servers under their header, with what waits for
    /// the person's answer in view above them.
    fn list(&self, has_keys: bool, cx: &mut Context<Self>) -> gpui::Stateful<gpui::Div> {
        let servers = self.servers.read(cx);
        let (among_servers, form) = (!servers.is_empty(cx), servers.is_asking());
        let mut waiting = self.sessions.update(cx, |view, cx| {
            view.among_servers = among_servers;
            view.gives_way = form;
            view.waiting(cx)
        });
        waiting.extend(self.servers.update(cx, |view, cx| view.waiting(cx)));
        let refused = self.refused.as_ref();
        let refused = refused.map(|error| line(error).text_color(theme::NEGATIVE));
        let waits = refused.is_some() || !waiting.is_empty();
        let hint = self.hint.clone();
        let add = div()
            .id("add-server-hint")
            .debug_selector(|| "add-server".to_owned())
            .flex_none()
            .tooltip(move |window, cx| hint("Add a server (Ctrl+N)", None, window, cx))
            .child(
                Button::new("add-server")
                    .ghost()
                    .xsmall()
                    .icon(IconName::Plus)
                    .accessibility_label("Add a server")
                    .on_click(cx.listener(|view, _, window, cx| view.add_server(window, cx))),
            );
        div()
            .id("agents")
            .debug_selector(|| "agents".to_owned())
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::key_down))
            .role(gpui::Role::List)
            .aria_label("Agent sessions")
            .relative()
            .flex()
            .flex_col()
            .overflow_hidden()
            .border_t_1()
            .border_color(theme::LINE)
            .child(section_header("AGENT SESSIONS", false).child(add))
            .when(waits, |list| {
                list.child(
                    // It scrolls where a low window has no room for all.
                    div()
                        .id("waiting")
                        .min_h_0()
                        .flex()
                        .flex_col()
                        .overflow_y_scroll()
                        .children(refused)
                        .children(waiting),
                )
            })
            .child(self.page(cx))
            // Also with a session chosen: its card looks the same without the
            // keys.
            .children(has_keys.then(|| {
                div()
                    .debug_selector(|| "list-has-keys".to_owned())
                    .absolute()
                    .inset_0()
                    .border_1()
                    .border_color(theme::FG_2)
            }))
    }

    fn session_list(
        &self,
        sidebar: gpui::Div,
        narrow: bool,
        has_keys: bool,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        match narrow {
            true => sidebar
                .child(
                    div()
                        .flex_none()
                        .px(theme::ui(6.))
                        .pt(theme::ui(4.))
                        .child(self.list_entry(cx)),
                )
                .when(self.panel, |sidebar| {
                    sidebar.child(self.over_page(has_keys, cx))
                }),
            false => sidebar.child(
                self.list(has_keys, cx)
                    .flex_shrink(GIVES_WAY)
                    .min_h(theme::ui(SECTION_HEIGHT + 60.)),
            ),
        }
    }

    fn screens(&self, cx: &mut Context<Self>) -> [gpui::AnyElement; 2] {
        let hint = |id: &'static str, text: &'static str, button: Button| {
            let hint = self.hint.clone();
            div()
                .id(SharedString::from(format!("{id}-hint")))
                .debug_selector(|| id.to_owned())
                .flex_none()
                .tooltip(move |window, cx| hint(text, None, window, cx))
                .child(button)
                .into_any_element()
        };
        let button = |id: &'static str, label: &'static str, icon| {
            let button = Button::new(id).ghost().small();
            button.icon(icon).accessibility_label(label)
        };
        [
            hint(
                "history",
                "History",
                button("history", "History", IconName::ScrollText)
                    .selected(matches!(self.facts.screen, OpenScreen::History))
                    .on_click(cx.listener(|_, _, _, cx| {
                        cx.emit(SidebarEvent::History { by_keys: false });
                    })),
            ),
            hint(
                "usage",
                "Usage",
                button("usage", "Usage", IconName::Activity)
                    .selected(matches!(self.facts.screen, OpenScreen::Usage))
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(SidebarEvent::Usage))),
            ),
        ]
    }

    /// The list over the page, beside the rail.
    fn over_page(&self, has_keys: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let rail = theme::ui(RAIL);
        let width = theme::ui(PANEL).min(self.facts.window - rail);
        let list = div()
            .occlude()
            .track_focus(&self.panel_focus)
            .absolute()
            .top_0()
            .bottom_0()
            .left(rail)
            .w(width)
            .flex()
            .flex_col()
            .bg(theme::BG)
            .border_r_1()
            .border_color(theme::LINE_STRONG)
            .shadow_lg()
            .on_mouse_down_out(
                cx.listener(move |view, event: &MouseDownEvent, window, cx| {
                    // What is on the rail closes it by itself.
                    if event.position.x > frame(window).left + rail {
                        view.panel = false;
                        cx.notify();
                    }
                }),
            )
            .child(self.list(has_keys, cx).flex_1().min_h_0())
            .child(
                div()
                    .flex_none()
                    .p(theme::ui(4.))
                    .flex()
                    .gap_1()
                    .border_t_1()
                    .border_color(theme::LINE)
                    .children(self.screens(cx)),
            );
        deferred(list).with_priority(2)
    }

    /// Opens the list beside the rail.
    fn list_entry(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let asks = self.needs_you(cx);
        let label = match asks {
            true => "Agent sessions. An agent needs you.",
            false => "Agent sessions",
        };
        let id = match self.panel {
            true => "close-sessions",
            false => "open-sessions",
        };
        let hint = self.hint.clone();
        div()
            .id("sessions-hint")
            .debug_selector(|| "sessions".to_owned())
            .relative()
            .tooltip(move |window, cx| hint(label, None, window, cx))
            .child(
                // By what it does, which a key can change under a press.
                entry(self.facts.narrow, id, "Agent sessions", IconName::Bot)
                    .accessibility_label(label)
                    .selected(self.panel || self.watching)
                    .on_click(cx.listener(|view, _, window, cx| match view.panel {
                        true => view.leave(cx),
                        false => view.enter(window, cx),
                    })),
            )
            .when(asks, |entry| {
                entry.child(
                    div()
                        .debug_selector(|| "sessions-ask".to_owned())
                        .absolute()
                        .top(theme::ui(2.))
                        .right(theme::ui(8.))
                        .child(
                            Icon::new(IconName::CircleAlert)
                                .size(theme::ui(12.))
                                .text_color(theme::WARNING),
                        ),
                )
            })
    }
}

fn split(selected: Option<Selected>) -> (Option<SessionKey>, Option<Chosen>) {
    match selected {
        Some(Selected::Here(session)) => (Some(session), None),
        Some(Selected::There(chosen)) => (None, Some(chosen)),
        None => (None, None),
    }
}

fn line(text: &SharedString) -> gpui::Div {
    div()
        .flex_none()
        .px(theme::ui(10.))
        .py(theme::ui(6.))
        .text_size(theme::ui(theme::TEXT_XS))
        .child(text.clone())
}

impl Render for PageSidebar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let narrow = self.facts.narrow;
        let has_keys = self.focus.is_focused(window);
        self.panel &= narrow;
        let home = SidebarView::home(narrow, self.facts.home)
            .tooltip("Home")
            .on_click(cx.listener(|_, _, _, cx| cx.emit(SidebarEvent::Home)));
        let back = match &self.facts.screen {
            OpenScreen::Settings { back, .. } => Some(*back),
            _ => None,
        };
        let settings = self.facts.settings.then(|| {
            let entry = match back {
                Some(back) => entry(narrow, "leave-settings", "Back", IconName::ArrowLeft)
                    .accessibility_label(back)
                    .tooltip(format!("{back} (Ctrl+,)")),
                None => entry(narrow, "settings", "Settings", IconName::Settings)
                    .tooltip("Settings (Ctrl+,)"),
            };
            entry.on_click(cx.listener(|_, _, _, cx| cx.emit(SidebarEvent::Settings)))
        });
        SidebarView::frame(Self::width(narrow))
            .flex_none()
            .child(
                div()
                    .debug_selector(|| "home-entry".into())
                    .flex_none()
                    .h(theme::ui(TOP))
                    .px(theme::ui(6.))
                    .flex()
                    .items_center()
                    .child(home),
            )
            .map(|frame| {
                let screen = &self.facts.screen;
                self.sidebar
                    .body(frame, screen, Layout::Page, narrow, self.rows, cx)
            })
            .when(back.is_none(), |frame| {
                self.session_list(frame, narrow, has_keys, cx)
            })
            .child(
                div()
                    .flex_none()
                    .p(theme::ui(6.))
                    .flex()
                    .items_center()
                    .gap_1()
                    .when(!narrow, |footer| {
                        footer.border_t_1().border_color(theme::LINE)
                    })
                    .child(
                        div()
                            .debug_selector(|| "settings".to_owned())
                            .flex_1()
                            .min_w_0()
                            .children(settings),
                    )
                    .when(!narrow, |footer| footer.children(self.screens(cx))),
            )
    }
}
