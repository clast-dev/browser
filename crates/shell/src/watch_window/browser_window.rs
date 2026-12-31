//! The window's one frame: the sidebar, the toolbar and the page area, which
//! holds the start page, a tab of the person's own or an agent's.

use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use clast_browser_sdk::{DriveInput, Endpoint, Tab};
use gpui::{
    Context, Entity, FocusHandle, KeyDownEvent, KeyUpEvent, Keystroke, Modifiers, MouseButton,
    NavigationDirection, Pixels, ScrollHandle, SharedString, Size, Subscription, SvgRenderer, Task,
    Window, canvas, div, prelude::*,
};
use gpui_component::{
    Sizable as _,
    button::{Button, ButtonVariants as _},
};
use gpui_kit_assets::IconName;
use tokio::sync::mpsc;

use super::composing::Place;
use super::files::Files;
use super::leave::{HandedBack, Target};
use super::own::{self, OwnTabs};
use super::screens::Open;
use super::session_list::{self, Connection};
use super::{Link, WatchWindow, content_size, hint, session_tabs};
use crate::address_prefix::Prefix;
use crate::history::{self, Change};
use crate::search::{search_engine, search_url, submission_url};
use crate::sessions::{self, clean, cut};
use crate::settings_search;
use crate::suggest::{self, Remote, Suggestion};
use crate::ui::address::{
    AddressEvent, AddressView, Destination, SuggestionFacts, SuggestionUpdate,
};
use crate::ui::home::{HomeEvent, HomeView, page_title};
use crate::ui::servers::{Chosen, app_servers};
use crate::ui::sessions::{Hint, NamedTab};
use crate::ui::sidebar::{OpenScreen, PageSidebar, Selected, SidebarEvent, SidebarFacts, Watched};
use crate::ui::tabs::{TabAction, TabItem, TabsEvent, TabsView};
use crate::ui::theme;
use crate::watched_input::visible_char;
use crate::{TabCommand, TabRow};

/// A narrower window has a rail for a sidebar.
pub(super) const NARROW_BELOW: f32 = 640.;
/// Longer page titles are cut in the window's title.
pub(super) const MAX_TITLE: usize = 80;
/// An address of an agent's tab that is longer shows cut off, and an edit of
/// it starts empty.
const MAX_ADDRESS: usize = 2048;

/// Whether the shown tab leaves the start page.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Leaving {
    No,
    /// The page was sent somewhere, and its browser has yet to say so.
    Asked,
    /// It loads. When that ends with the tab still blank, as after a download,
    /// it stayed.
    Loading,
}

/// How long the field keeps an address that no load starts for. The page on
/// show could pass for that of the address.
const SETS_OUT_WITHIN: Duration = Duration::from_secs(5);

/// A load of the shown tab that the list knows nothing of yet.
struct SettingOut {
    url: String,
    /// The address of the page it leaves.
    from: String,
    since: Instant,
}

impl SettingOut {
    fn new(url: &str, from: &str) -> Self {
        Self {
            url: url.to_owned(),
            from: from.to_owned(),
            since: Instant::now(),
        }
    }

    fn is_ahead(&self, row: &TabRow) -> bool {
        !row.loading && row.url == self.from && self.since.elapsed() < SETS_OUT_WITHIN
    }
}

/// What the page area is for.
pub(super) enum Showing {
    /// The start page, apart from any tab.
    Home,
    /// The one of the person's tabs that is on show among theirs. A blank one
    /// shows the start page, too.
    Own,
    Agent(Entity<WatchWindow>),
}

pub(super) struct BrowserWindow {
    focus: FocusHandle,
    pub(super) endpoint: Endpoint,
    pub(super) tasks: tokio::runtime::Handle,
    pub(super) svg: SvgRenderer,
    pub(super) sidebar: Entity<PageSidebar>,
    pub(super) own: Entity<OwnTabs>,
    pub(super) address: Entity<AddressView>,
    home: Entity<HomeView>,
    files: Entity<Files>,
    pub(super) showing: Showing,
    /// Settings, History or Usage over the start page, which is on show then.
    pub(super) screen: Option<Open>,
    /// A tab on its way back after a screen, for which the field has what the
    /// person typed before.
    pub(super) drafted: Option<Tab>,
    /// The person's tab on show, and its page once it has one to show.
    pub(super) shown: Option<Tab>,
    pub(super) page: Option<Entity<WatchWindow>>,
    /// The person chose this one of their tabs while the window showed
    /// something else, and it is not on show among theirs yet.
    pub(super) wanted: Option<Tab>,
    /// A tab the person asked for is on its way. The start page shows for it
    /// already.
    pub(super) expecting: bool,
    pub(super) leaving: Leaving,
    /// Where the shown tab was just sent, until the list says that it loads.
    setting_out: Option<SettingOut>,
    /// Whether the start page was on show at the last change.
    at_home: bool,
    /// The address of the agent's tab that the field has, and whether the
    /// person can change it.
    agent_address: Option<(String, bool)>,
    /// The keys went from the address to a card. What the person typed waits there
    /// for the way back, with the engine they chose for it.
    address_waits: Option<Option<Prefix>>,
    /// The tab the person switched to from a card, whose page gets the keys once
    /// it is on show.
    leaves_card_for: Option<Tab>,
    /// Why what the person entered went nowhere.
    error: Option<SharedString>,
    /// The text that error is about.
    refused: SharedString,
    /// The size of the page area as last drawn.
    pub(super) area: Rc<Cell<Size<Pixels>>>,
    pub(super) suggestions: ScrollHandle,
    /// The changes to this computer's sessions, on their way to its service.
    pub(super) asks: mpsc::UnboundedSender<(Connection, sessions::Change)>,
    /// The connection the listed sessions come from.
    pub(super) connection: Connection,
    /// Where the input method composes, as far as it has said.
    pub(super) composing: Option<Place>,
    _listener: Task<()>,
    /// Of the agent's page.
    agent_events: Vec<Subscription>,
    _subscriptions: Vec<Subscription>,
}

impl BrowserWindow {
    /// Without `first` it shows the person's tab shown last, or the start page
    /// when they have none.
    pub fn new(
        endpoint: Endpoint,
        tasks: tokio::runtime::Handle,
        svg: SvgRenderer,
        first: Option<Target>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        window.set_window_title("Clast Browser");
        // The app can outlive the window, and gpui drops a closed window's
        // view only seconds later. The person's control ends right here.
        let view = cx.weak_entity();
        window.on_window_should_close(cx, move |window, cx| {
            view.update(cx, |view, cx| view.leave(window, cx)).ok();
            true
        });
        let own = own::own_tabs(&endpoint, &tasks, cx);
        let servers = app_servers(endpoint.state_dir.clone(), tasks.clone(), cx);
        let sidebar = cx.new(|cx| {
            let tabs = TabsView::new(Some(|text, _, window, cx| {
                hint(text.to_owned().into(), window, cx)
            }))
            .with_hints("New tab (Ctrl+T)", "Close tab (Ctrl+W)")
            .with_one_engine();
            let hint: Hint =
                Rc::new(|text, _, window, cx| hint(text.to_owned().into(), window, cx));
            PageSidebar::new(tabs, servers, hint, window, cx)
        });
        let address = cx.new(|cx| {
            let hint = |text: &str, window: &mut Window, cx: &mut gpui::App| {
                hint(text.to_owned().into(), window, cx)
            };
            let mut view = AddressView::new(Some(hint), window, cx);
            view.offer_only(offered);
            view
        });
        let field = address.read(cx).focus_handle(cx);
        let input = address.read(cx).input().clone();
        let dir = endpoint.state_dir.clone();
        let home = cx.new(|_| HomeView::new(dir.as_deref()));
        let files = own.read(cx).files().clone();
        cx.on_release(|view, cx| view.files.update(cx, |files, _| files.leave()))
            .detach();
        let subscriptions = vec![
            cx.observe_in(&own, window, |view, _, window, cx| view.sync(window, cx)),
            cx.subscribe_in(&sidebar, window, Self::sidebar_event),
            cx.observe(&sidebar, |_, _, cx| cx.notify()),
            cx.subscribe_in(&address, window, |view, _, event, window, cx| match event {
                // Not once the keys are elsewhere, which ends a composition.
                AddressEvent::Changed if !view.address.read(cx).has_focus(window, cx) => {}
                AddressEvent::Changed => view.suggest(window, cx),
                AddressEvent::Submit => view.submit(window, cx),
                AddressEvent::Dismissed => cx.notify(),
            }),
            cx.observe(&address, |_, _, cx| cx.notify()),
            cx.on_focus(&field, window, |view, _, cx| {
                if let Some(page) = view.typed_page().cloned() {
                    page.update(cx, |page, cx| page.lend_keys(cx));
                }
            }),
            // A press in an agent's page drops what was typed for it. Another
            // window that takes the keys does not.
            cx.on_blur(&field, window, |view, window, cx| {
                if !window.is_window_active() {
                    return;
                }
                let waits = view.address_waits.clone();
                if waits.is_none() && view.agent().is_some() {
                    return view.restore_address(window, cx);
                }
                view.address.update(cx, |address, cx| {
                    address.settle(window, cx);
                    if let Some(engine) = waits {
                        address.refused(engine, cx);
                    }
                });
            }),
            cx.observe_in(&input, window, |view, _, window, cx| {
                view.follow_composition(window, cx);
            }),
            cx.subscribe_in(&home, window, |view, _, event, window, cx| match event {
                HomeEvent::Open(url) => view.open_site(url, window, cx),
                HomeEvent::Layout { layout, changed } => {
                    if *changed
                        && let Some(dir) = &view.endpoint.state_dir
                        && let Err(error) = layout.save(dir)
                    {
                        let why = format!("Could not save the layout: {error}");
                        view.error = Some(why.into());
                    }
                    // A press there can end after a screen opened.
                    view.focus_page(window, cx);
                }
            }),
            cx.observe_in(&files, window, |view, _, window, cx| {
                view.follow_dialogs(window, cx);
                cx.notify();
            }),
            cx.subscribe_in(&files, window, |view, files, _, window, cx| {
                if matches!(view.showing, Showing::Own)
                    && !files.update(cx, |files, cx| files.give_back(window, cx))
                {
                    view.focus_page(window, cx);
                }
            }),
            Self::intercept_keys(window, cx),
            // What had the keys is gone, as a button after its last use. They
            // stay as near as they can.
            cx.on_focus_lost(window, |view, window, cx| {
                // GPUI draws no new focus that it gets here.
                window.defer(cx, |window, _| window.refresh());
                if view.leave_card(window, cx) {
                    return;
                }
                let near = window.focus_lost_restore_target(cx);
                match near.filter(|near| *near != view.focus) {
                    Some(near) => near.focus(window, cx),
                    None => view.focus_page(window, cx),
                }
            }),
        ];
        let (asks, listener) = session_list::listen(&endpoint, &tasks, cx);
        let focus = cx.focus_handle();
        // A press beside a screen, on nothing that takes the keys. They stay.
        cx.on_focus(&focus, window, |view, window, cx| {
            if let Some(open) = &view.screen {
                open.focus(window, cx);
            }
        })
        .detach();
        let mut view = Self {
            focus,
            endpoint,
            tasks,
            svg,
            sidebar,
            own,
            address,
            home,
            files,
            showing: Showing::Home,
            screen: None,
            drafted: None,
            shown: None,
            page: None,
            wanted: None,
            expecting: false,
            leaving: Leaving::No,
            setting_out: None,
            at_home: true,
            agent_address: None,
            address_waits: None,
            leaves_card_for: None,
            error: None,
            refused: SharedString::default(),
            area: Rc::default(),
            suggestions: ScrollHandle::new(),
            asks,
            connection: 0,
            composing: None,
            _listener: listener,
            agent_events: Vec::new(),
            _subscriptions: subscriptions,
        };
        view.focus.focus(window, cx);
        let first = first.unwrap_or_else(|| match view.own.read(cx).has_tabs() {
            true => Target::OwnTabs,
            false => Target::Home,
        });
        match first {
            Target::OwnTabs => view.enter_own(None, None, window, cx),
            Target::NewTab(address) => view.enter_own(None, Some(address), window, cx),
            first => {
                view.go_to(first, window, cx);
                return view;
            }
        }
        // The page needs the size of its area, which the first drawing tells.
        cx.defer_in(window, Self::arrive);
        view
    }

    /// The same for a window that the person opens, which looks at their servers.
    pub fn opened(self, cx: &mut Context<Self>) -> Self {
        self.sidebar.update(cx, |view, _| view.opened());
        self
    }

    /// The agent's page on show.
    pub(super) fn agent(&self) -> Option<&Entity<WatchWindow>> {
        match &self.showing {
            Showing::Agent(page) => Some(page),
            Showing::Home | Showing::Own => None,
        }
    }

    /// The start page shows on its own, for a blank tab of the person's and
    /// while they have none.
    pub(super) fn shows_home(&self, cx: &gpui::App) -> bool {
        match self.showing {
            _ if self.screen.is_some() => false,
            Showing::Home => true,
            Showing::Agent(_) => false,
            Showing::Own => {
                let own = self.own.read(cx);
                // A closed tab opens behind it.
                (self.wanted.as_ref()).is_none_or(|tab| own.is_saved(tab))
                    && (self.expecting
                        || self.shown.is_none()
                        || own.starts_blank() && self.leaving == Leaving::No)
            }
        }
    }

    /// Shows `target`, unless the agent's tab on show has to be handed back or
    /// something in it saved first. That tab says so then, and Settings does of
    /// what it refuses.
    pub(super) fn go_to(&mut self, target: Target, window: &mut Window, cx: &mut Context<Self>) {
        // Also when the tab on show says why the person stays there.
        self.sidebar.update(cx, |view, cx| view.close_panel(cx));
        // The way back, an offer and an alert can be older than the list.
        let target = match target {
            Target::Tab(link, _) if link.has_lost_server(cx) => Target::Home,
            Target::OwnTab(tab) => Target::OwnTab(self.own.read(cx).current(&tab)),
            target => target,
        };
        if let Some(page) = self.agent().cloned() {
            if !page.update(cx, |page, cx| page.lets_go(&target, window, cx)) {
                return;
            }
            let within = page.read(cx).of_session(&target).cloned();
            if let Some(tab) = within {
                page.update(cx, |page, cx| page.watch(tab, window, cx));
                self.error = None;
                self.agent_changed(window, cx);
                return;
            }
        }
        if !self.screen_lets_go(window, cx) {
            return;
        }
        let own = matches!(self.showing, Showing::Own);
        match target {
            Target::Home => {
                self.leave(window, cx);
                self.start_home(window, cx);
            }
            Target::OwnTabs if own => self.focus_page(window, cx),
            Target::OwnTab(tab) if own => self.select(&tab, window, cx),
            Target::NewTab(address) if own => self.open_tab(address, window, cx),
            Target::OwnTabs => {
                self.leave(window, cx);
                self.enter_own(None, None, window, cx);
                self.arrive(window, cx);
            }
            Target::OwnTab(tab) => {
                self.leave(window, cx);
                self.enter_own(Some(tab), None, window, cx);
                self.arrive(window, cx);
            }
            Target::NewTab(address) => {
                self.leave(window, cx);
                self.enter_own(None, Some(address), window, cx);
                self.arrive(window, cx);
            }
            Target::Tab(link, tab) => {
                self.leave(window, cx);
                self.show_agent(*link, tab, window, cx);
            }
            Target::Server(chosen) => {
                self.leave(window, cx);
                self.start_home(window, cx);
                self.sidebar.update(cx, |view, cx| {
                    view.choose(Some(Selected::There(chosen)), cx);
                    view.enter(window, cx);
                });
            }
            Target::Settings(_) | Target::History { .. } | Target::Usage => {
                self.show_screen(&target, window, cx);
            }
        }
        cx.notify();
    }

    /// Lets go of what the page area shows, for the start page. The person's
    /// tabs stay open, and the list marks the session they leave.
    pub(super) fn leave(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        (self.screen, self.drafted) = (None, None);
        self.agent_events.clear();
        match std::mem::replace(&mut self.showing, Showing::Home) {
            Showing::Home => {}
            Showing::Own => {
                self.leave_page(window, cx);
                self.files.update(cx, |files, _| files.leave());
                (self.shown, self.wanted) = (None, None);
                (self.expecting, self.leaving) = (false, Leaving::No);
            }
            Showing::Agent(page) => {
                let left = page.update(cx, |page, cx| {
                    page.depart(window, cx);
                    page.link.left()
                });
                if left.is_some() {
                    self.sidebar.update(cx, |view, cx| view.choose(left, cx));
                }
            }
        }
        self.error = None;
    }

    fn start_home(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.at_home = true;
        self.address.update(cx, |view, cx| {
            view.sync("", true, true, window, cx);
        });
        self.focus_address(false, window, cx);
        window.set_window_title("Clast Browser");
        // It makes no workspace: that would be one more session, and would keep
        // the service running for a person who has no tab.
        self.own.update(cx, OwnTabs::discover);
        self.sync_home(cx);
    }

    /// Watches a tab of an agent.
    fn show_agent(&mut self, link: Link, tab: Tab, window: &mut Window, cx: &mut Context<Self>) {
        // The command line does not know when the session was made. The page
        // learns it.
        let session = link.left();
        let mut marked = session.is_some();
        self.sidebar.update(cx, |view, cx| view.choose(session, cx));
        let page = cx.new(|cx| WatchWindow::new(link, tab, window, cx));
        self.agent_events = vec![
            cx.observe_in(&page, window, move |view, page, window, cx| {
                let session = page.read(cx).link.left().filter(|_| !marked);
                if session.is_some() {
                    marked = true;
                    // The person may have chosen one in the list meanwhile.
                    if view.sidebar.read(cx).selected(cx).is_none() {
                        view.sidebar.update(cx, |view, cx| view.choose(session, cx));
                    }
                }
                view.follow_composition(window, cx);
                view.follow_dialogs(window, cx);
                view.agent_changed(window, cx);
            }),
            cx.subscribe_in(
                &page,
                window,
                |view, page, HandedBack(target), window, cx| {
                    if view.has_closed(target, cx) {
                        page.update(cx, |page, cx| page.stay_for_closed(cx));
                    } else if view.is_closing(target, cx) {
                        // The answer to that comes with news of the tabs.
                        page.update(cx, |page, _| page.after_hand_back = Some(target.clone()));
                    } else {
                        view.go_to(target.clone(), window, cx);
                    }
                },
            ),
        ];
        self.showing = Showing::Agent(page);
        self.agent_address = None;
        self.agent_changed(window, cx);
    }

    /// Whether `target` is one of the person's tabs that is gone.
    fn has_closed(&self, target: &Target, cx: &gpui::App) -> bool {
        let Target::OwnTab(tab) = target else {
            return false;
        };
        let own = self.own.read(cx);
        let tab = own.current(tab);
        !own.rows().iter().any(|row| row.tab == tab)
    }

    /// Whether it is one that was asked to close. The service can refuse that.
    fn is_closing(&self, target: &Target, cx: &gpui::App) -> bool {
        matches!(target, Target::OwnTab(tab) if self.own.read(cx).is_closing(tab))
    }

    /// Follows the agent's tab: the field has its address, and what the person
    /// typed there goes when they cannot send it any more.
    fn agent_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(page) = self.agent().cloned() else {
            return;
        };
        cx.notify();
        let page = page.read(cx);
        let now = (page.address().to_owned(), page.can_drive());
        // As for most of the frames of a page.
        if self.agent_address.as_ref() == Some(&now) {
            return;
        }
        window.set_window_title(&match &page.link.server {
            Some(on) => format!("Clast Browser — Watched tab on {}", on.name),
            None => "Clast Browser — Watched tab".to_owned(),
        });
        let edits = now.1;
        let typing = self.address.read(cx).has_focus(window, cx);
        if !edits || self.address_waits.is_none() {
            self.address.update(cx, |view, cx| {
                view.sync(&editable(&now.0), !edits, true, window, cx);
            });
        }
        if typing && !edits {
            self.focus_page(window, cx);
        }
        self.agent_address = Some(now);
    }

    /// Goes back to the person's tabs: to the one shown last, to `wanted`, or
    /// to a new one that goes to its address. [`Self::arrive`] comes next.
    fn enter_own(
        &mut self,
        wanted: Option<Tab>,
        new_tab: Option<Option<String>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.showing = Showing::Own;
        // The tab is marked, and no session.
        self.sidebar.update(cx, |view, cx| view.choose(None, cx));
        self.expecting = self.own.update(cx, |own, cx| {
            // A tab asked for before the window showed something else may have
            // come meanwhile.
            let expecting = own.is_awaited(new_tab.is_some(), cx);
            own.discover(cx);
            expecting
        });
        // The field has the address that the new tab goes to.
        if !matches!(new_tab, Some(Some(_))) {
            let url = self.own.read(cx).first_address.clone().unwrap_or_default();
            self.address.update(cx, |address, cx| {
                address.sync(&url, true, true, window, cx);
            });
        }
        if let Some(tab) = wanted {
            self.wanted = Some(tab.clone());
            let select = TabCommand::Select(tab);
            self.own.update(cx, |own, cx| own.control(select, cx));
        }
        if let Some(address) = new_tab {
            self.open_tab(address, window, cx);
        }
    }

    fn arrive(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // News of the tabs can have brought a page already.
        if self.page.is_none() {
            self.focus_address(false, window, cx);
        }
        self.sync(window, cx);
    }

    /// Follows the person's tabs as the service has them now.
    fn sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.showing, Showing::Own) {
            if let Some(page) = self.agent().cloned() {
                page.update(cx, |page, cx| {
                    page.drop_offer(|_, target, cx| self.has_closed(target, cx), cx);
                    // It can have waited for one of the tabs to close.
                    page.finish_hand_back(cx);
                });
            }
            self.sync_home(cx);
            self.refresh_suggestions(SuggestionUpdate::Refresh, cx);
            cx.notify();
            return;
        }
        if let Some(wanted) = &mut self.wanted {
            let own = self.own.read(cx);
            // Its tab from the last time is open now. What the person typed
            // meanwhile stays.
            let current = own.current(wanted);
            if current != *wanted {
                if self.drafted.as_ref() == Some(wanted) {
                    self.drafted = Some(current.clone());
                }
                let address = self.address.read(cx);
                if address.is_edited(cx) && address.has_focus(window, cx) {
                    self.drafted = Some(current.clone());
                }
                *wanted = current;
            }
            let active = own.frame().active();
            let comes = own.error().is_none()
                && !self.expecting
                && active.is_none_or(|row| row.tab != *wanted)
                && own.rows().iter().any(|row| row.tab == *wanted);
            if comes {
                cx.notify();
                return;
            }
            self.wanted = None;
        }
        let arrival = (self.own).update(cx, |own, _| own.take_arrival());
        let own = self.own.read(cx);
        let row = own.frame().active().cloned();
        let shown = row.as_ref().map(|row| row.tab.clone());
        let blank = row.as_ref().is_some_and(|row| row.url == "about:blank");
        let mut rows = own.frame().tabs().iter();
        let at = rows.position(|row| Some(&row.tab) == shown.as_ref());
        let switched = shown != self.shown;
        if switched {
            self.leave_page(window, cx);
            self.leaving = Leaving::No;
            self.error = None;
            self.shown = shown;
            if let Some(at) = at {
                self.sidebar.read(cx).scroll_to_tab(at, cx);
            }
        }
        let drafted = switched
            && self
                .drafted
                .take()
                .is_some_and(|tab| self.shown == Some(tab));
        let back = (self.shown.clone().filter(|_| switched && !self.expecting))
            .and_then(|tab| self.own.update(cx, |own, _| own.take_back(&tab)));
        if let Some((url, going)) = &back {
            self.address.update(cx, |view, cx| {
                view.sync(url, !drafted, true, window, cx);
            });
            if *going {
                self.leaving = Leaving::Loading;
            }
        }
        self.leaving = match (self.leaving, &row) {
            (Leaving::Asked | Leaving::Loading, Some(row)) if blank && row.loading => {
                Leaving::Loading
            }
            (Leaving::Asked, _) if blank => Leaving::Asked,
            _ => Leaving::No,
        };
        // The tab this window asked for came, or it did not.
        let arrival = arrival.filter(|_| std::mem::take(&mut self.expecting));
        let failed = matches!(arrival, Some(None));
        let mut first = None;
        if let Some(tab) = &arrival {
            first = self.own.update(cx, |own, _| own.first_address.take());
            first = first.filter(|_| tab.is_some() && *tab == self.shown);
        }
        // It can have set out before the person left it, or since they are
        // back, and one that did not open leaves the field empty.
        let heading = self.own.read(cx).first_heading().map(str::to_owned);
        let heading =
            heading.filter(|_| !self.expecting && (failed || self.leaving == Leaving::No));
        if switched {
            let from = row.as_ref().map_or("", |row| &row.url);
            let to = back.as_ref().map(|(url, _)| url);
            self.setting_out = to.map(|to| SettingOut::new(to, from));
        }
        let still = |to: &SettingOut| row.as_ref().is_some_and(|row| to.is_ahead(row));
        self.setting_out = self.setting_out.take().filter(still);
        let going = self.setting_out.as_ref().map(|to| to.url.clone());
        first = first.or(back.and_then(|(url, going)| (!going).then_some(url)));
        self.sync_title(row.as_ref(), window);
        let url = row.as_ref().map_or("", |row| match row.url.as_str() {
            "about:blank" => heading.as_deref().unwrap_or_default(),
            url => going.as_deref().unwrap_or(url),
        });
        if failed && self.shown.is_none() {
            // The address went nowhere, so it is the person's to send again.
            self.address.update(cx, |view, _| view.submitted(""));
            if !self.card_has_keys(window, cx) {
                self.focus_address(false, window, cx);
            }
        } else if first.is_none()
            && !self.expecting
            && (self.leaving == Leaving::No || heading.is_some())
        {
            // What the person typed for the new tab meanwhile stays.
            let replaces = switched && arrival.is_none() && !drafted;
            // Nor does the end of the service take it away.
            let ended = !self.own.read(cx).is_started();
            let replaces = replaces && !(ended && self.address.read(cx).is_edited(cx));
            if replaces || self.address_waits.is_none() {
                self.address.update(cx, |view, cx| {
                    view.sync(url, replaces, true, window, cx);
                });
            }
        }
        if heading.is_some() {
            self.leaving = Leaving::Loading;
        }
        if let Some(url) = first {
            self.send_page(DriveInput::Navigate { url }, window, cx);
            // The person may be at the next address already, or at a card.
            if !self.address.read(cx).is_edited(cx) && !self.card_has_keys(window, cx) {
                self.focus_page(window, cx);
            }
        } else if !self.shows_home(cx) && (self.page.is_none() || self.at_home) {
            if self.page.is_none() {
                self.show_page(None, window, cx);
            }
            // The page came after the start page or a blank one, while nobody typed.
            let address = self.address.read(cx);
            let waits = failed || !switched && address.has_focus(window, cx);
            if waits && !address.is_edited(cx) && !self.card_has_keys(window, cx) {
                self.focus_page(window, cx);
            }
        }
        // A tab that a page opened takes the keys from no card.
        let own = self.own.read(cx);
        let on_show = |tab: &mut Tab| self.shown.as_ref() == Some(&own.current(tab));
        let chosen = switched && self.leaves_card_for.take_if(on_show).is_some();
        let keeps = drafted || !chosen && self.card_has_keys(window, cx);
        if switched && arrival.is_none() && !self.expecting && !keeps {
            self.focus_page(window, cx);
        } else if self.shows_home(cx) && self.page_has_keys(window, cx) {
            // Back at the start page, which covers the tab's page.
            self.focus_address(false, window, cx);
        }
        if let Some(page) = self.page.clone() {
            let why = self.own.read(cx).failure().map(str::to_owned);
            page.update(cx, |page, cx| {
                page.has_no_page(why.as_deref(), cx);
                // From here on the list knows whether it loads.
                if row.as_ref().is_some_and(|row| row.loading) {
                    page.loads.asked = None;
                }
            });
        }
        self.at_home = self.shows_home(cx);
        self.sync_home(cx);
        self.refresh_suggestions(SuggestionUpdate::Refresh, cx);
        let shown = self.shown.clone().filter(|_| !self.expecting);
        self.files.update(cx, |files, cx| files.show(shown, cx));
        cx.notify();
    }

    fn sync_title(&self, row: Option<&TabRow>, window: &mut Window) {
        let page = row.map(|row| clean(&row.title)).unwrap_or_default();
        match page.is_empty() {
            true => window.set_window_title("Clast Browser"),
            false => window.set_window_title(&format!("{} — Clast Browser", cut(&page, MAX_TITLE))),
        }
    }

    pub(super) fn sync_home(&self, cx: &mut Context<Self>) {
        let own = self.own.read(cx);
        // The service finds the sites for the person's own workspace alone.
        if !own.is_started() {
            return self.home.update(cx, HomeView::wait_for_tab);
        }
        let (frame, acts) = (own.frame().clone(), own.workspace().is_some());
        let query = match self.shows_home(cx) {
            true => self.address.read(cx).text(cx),
            false => SharedString::default(),
        };
        self.home.update(cx, |view, cx| {
            let failed = |tab: &TabRow| tab.navigation_error.is_some();
            let title = |url: &str| page_title(frame.tabs(), failed, url);
            view.show(frame.dev_servers(), title, &query, acts, cx);
        });
    }

    /// Lets go of the shown tab's page. The tab stays open, and goes to the
    /// address the person entered last.
    fn leave_page(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // The shortcuts need the focus somewhere in the window.
        if self.page_has_keys(window, cx) {
            self.focus.focus(window, cx);
        }
        if let Some(page) = self.page.take() {
            let (tab, unsent) = page.update(cx, |page, cx| {
                (page.tab.clone(), page.leave_own(window, cx))
            });
            if let Some((url, before)) = unsent {
                self.own.update(cx, |own, _| {
                    if !own.is_closing(&tab) {
                        own.send_off(tab, url, before);
                    }
                });
            }
        }
    }

    fn show_page(&mut self, load: Option<DriveInput>, window: &mut Window, cx: &mut Context<Self>) {
        self.leave_page(window, cx);
        let own = self.own.read(cx);
        let (Some(tab), Some(workspace)) = (self.shown.clone(), own.workspace()) else {
            return;
        };
        // Taking it again would keep it from closing.
        if own.is_closing(&tab) {
            return;
        }
        let (tasks, svg) = (self.tasks.clone(), self.svg.clone());
        let made = workspace.created_ms;
        let mut link = Link::new(&workspace.endpoint, &workspace.id, made, tasks, svg);
        let (load, before) = self.own.update(cx, |own, _| {
            let load = load.or_else(|| {
                let (url, going) = own.take_back(&tab)?;
                (!going).then_some(DriveInput::Navigate { url })
            });
            let before = load.as_ref().and_then(|load| own.hand_over(&tab, load));
            (load, before)
        });
        link.own = Some(own::Unsent::after(before));
        let area = self.area.get();
        let page = cx.new(|cx| WatchWindow::own(link, tab, area, load, window, cx));
        cx.observe_in(&page, window, |view, page, window, cx| {
            let tab = page.update(cx, |page, _| {
                std::mem::take(&mut page.load_closed).then(|| page.tab.clone())
            });
            if let Some(tab) = tab {
                view.own.update(cx, |own, _| own.dismiss(&tab));
                if view.leaving == Leaving::Asked {
                    // That load did not even start.
                    view.leaving = Leaving::No;
                    view.sync(window, cx);
                }
            }
            view.follow_composition(window, cx);
            cx.notify();
        })
        .detach();
        self.page = Some(page);
    }

    /// Sends the shown tab somewhere, and gives its page the keys.
    fn go(&mut self, input: DriveInput, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(page) = self.agent().cloned() {
            page.update(cx, |page, cx| page.go(input, cx));
            // Until it is there, the field has the address of the page on show.
            self.agent_address = None;
            self.agent_changed(window, cx);
            self.focus_page(window, cx);
            return;
        }
        // Its tab has nothing to reload yet.
        let own = self.own.read(cx);
        let unloaded = self.shown.as_ref().and_then(|tab| own.unloaded(tab));
        let input = match (input, unloaded) {
            (DriveInput::Reload, Some(url)) => DriveInput::Navigate { url: url.into() },
            (input, _) => input,
        };
        self.send_page(input, window, cx);
        self.focus_page(window, cx);
        self.at_home = self.shows_home(cx);
        cx.notify();
    }

    /// A page whose watch ended starts again.
    fn send_page(&mut self, input: DriveInput, window: &mut Window, cx: &mut Context<Self>) {
        self.leaving = match &input {
            DriveInput::Navigate { url } if url != "about:blank" => Leaving::Asked,
            _ => Leaving::No,
        };
        let row = self.own.read(cx).frame().active();
        self.setting_out = match (&input, row) {
            (DriveInput::Navigate { url }, Some(row)) => Some(SettingOut::new(url, &row.url)),
            _ => None,
        };
        let running = self
            .page
            .clone()
            .filter(|page| page.read(cx).ended.is_none());
        if let Some(tab) = &self.shown {
            self.own.update(cx, |own, _| {
                // A page that starts goes on from it.
                if running.is_some() {
                    own.end_departure(tab);
                }
                own.sends(tab, &input);
            });
        }
        match running {
            Some(page) => page.update(cx, |page, cx| page.load_own(input, cx)),
            None => self.show_page(Some(input), window, cx),
        }
    }

    /// Gives the page the keys, or the address while the start page shows.
    fn focus_page(&self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(open) = &self.screen {
            return open.focus(window, cx);
        }
        match self.agent().or(self.page.as_ref()) {
            _ if self.shows_home(cx) => self.focus_address(false, window, cx),
            Some(page) => page.read(cx).focus.clone().focus(window, cx),
            None => self.focus.focus(window, cx),
        }
    }

    fn page_has_keys(&self, window: &Window, cx: &gpui::App) -> bool {
        let page = self.page.as_ref();
        page.is_some_and(|page| page.read(cx).focus.is_focused(window))
    }

    pub(super) fn focus_address(&self, select: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.address
            .update(cx, |view, cx| view.focus(select, window, cx));
    }

    /// Puts the shown tab's address back after text that did not go to it.
    fn restore_address(&self, window: &mut Window, cx: &mut Context<Self>) {
        let url = match &self.showing {
            Showing::Home => String::new(),
            Showing::Own => {
                let own = self.own.read(cx);
                let url = own.frame().active().map(|row| row.url.as_str());
                let url = url.filter(|url| *url != "about:blank");
                url.or(own.first_heading()).unwrap_or_default().to_owned()
            }
            Showing::Agent(page) => editable(page.read(cx).address()),
        };
        self.address.update(cx, |view, cx| {
            view.sync(&url, true, true, window, cx);
        });
    }

    /// Opens a tab that goes to `address`, or to the start page. One is on its
    /// way at a time, and an address meanwhile is for that one.
    fn open_tab(&mut self, address: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        self.drafted = None;
        if address.is_none() && !self.expecting {
            self.address.update(cx, |view, cx| {
                view.sync("", true, true, window, cx);
            });
            self.focus_address(false, window, cx);
        }
        if address.is_some() {
            (self.own).update(cx, |own, _| own.first_address = address);
        }
        if !std::mem::replace(&mut self.expecting, true) {
            self.leave_page(window, cx);
            self.own.update(cx, |own, cx| own.open(cx));
        }
        cx.notify();
    }

    fn close_tab(&mut self, tab: &Tab, window: &mut Window, cx: &mut Context<Self>) {
        if self.own.read(cx).is_closing(tab) {
            return;
        }
        let close = TabCommand::Close(tab.clone());
        self.own.update(cx, |own, cx| own.control(close, cx));
        if self.shown.as_ref() == Some(tab) {
            self.leave_page(window, cx);
        }
    }

    fn select(&mut self, tab: &Tab, window: &mut Window, cx: &mut Context<Self>) {
        let own = self.own.read(cx);
        if self.shown.as_ref() == Some(tab) && own.next_shown() == Some(tab) {
            self.focus_page(window, cx);
            return;
        }
        if self.own.read(cx).is_saved(tab) {
            self.wanted = Some(tab.clone());
        }
        self.leaves_card_for = self.card_has_keys(window, cx).then(|| tab.clone());
        let select = TabCommand::Select(tab.clone());
        self.own.update(cx, |own, cx| own.control(select, cx));
    }

    /// The next or the previous tab: of the person's, or of the session while
    /// an agent's is on show.
    fn select_neighbor(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(page) = self.agent() {
            let page = page.read(cx);
            let tabs = page.tabs.as_deref().unwrap_or_default();
            let watched = sessions::canonical(&page.tab.0);
            let next = session_tabs::neighbor(tabs, &watched, forward);
            if let Some(tab) = next.map(|tab| Tab(tab.id.clone())) {
                let target = Target::Tab(page.link.clone().into(), tab);
                self.go_to(target, window, cx);
            }
            return;
        }
        if let Some(tab) = self.own.read(cx).saved_on_show().cloned() {
            self.go_to(Target::OwnTab(tab), window, cx);
            return;
        }
        if matches!(self.showing, Showing::Home) {
            if self.own.read(cx).has_tabs() {
                self.go_to(Target::OwnTabs, window, cx);
            }
            return;
        }
        let rows = self.own.read(cx).frame().tabs();
        // Counted from the tab that the presses before this one lead to.
        let from = self.own.read(cx).next_shown();
        let at = rows.iter().position(|row| Some(&row.tab) == from);
        let next = match (at, rows.len()) {
            (Some(at), len) if forward => (at + 1) % len,
            (Some(at), len) => (at + len - 1) % len,
            (None, _) => return,
        };
        let tab = rows[next].tab.clone();
        self.select(&tab, window, cx);
    }

    fn open_site(&mut self, url: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.sync_home(cx);
        if self.shows_home(cx) && self.home.read(cx).opens(url) {
            self.open_address(url.to_owned(), url, window, cx);
        }
    }

    /// Opens `url` in the shown tab, or in a new one without that. `text` is
    /// what the person entered for it.
    fn open_address(
        &mut self,
        url: String,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.error = None;
        self.address.update(cx, |view, cx| {
            view.reset(cx);
            view.submitted(text);
        });
        if self.agent().is_some() || self.shown.is_some() && !self.expecting {
            self.go(DriveInput::Navigate { url }, window, cx);
        } else {
            self.go_to(Target::NewTab(Some(url)), window, cx);
            self.focus.focus(window, cx);
        }
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = (self.address).update(cx, |view, cx| view.submitted_text(window, cx));
        let Some(text) = text else { return };
        if self.shows_home(cx)
            && let Some(url) = self.home.read(cx).selected().map(str::to_owned)
        {
            self.open_site(&url, window, cx);
            return;
        }
        if text.trim().is_empty() && !self.address.read(cx).is_prefixed(cx) {
            return;
        }
        let dir = self.endpoint.state_dir.clone();
        let destination = self
            .address
            .update(cx, |view, cx| view.destination(text, dir.as_deref(), cx));
        match destination {
            Destination::Pick(suggestion) => self.pick(&suggestion, window, cx),
            Destination::Url { url, text } => self.open_address(url, &text, window, cx),
            Destination::Invalid(why) => self.refuse(why, cx),
            Destination::Prefixed { prefix, text, chip } => {
                if let Err(why) = self.follow_prefix(prefix, text.trim(), window, cx) {
                    self.refuse(why, cx);
                    self.address.update(cx, |view, cx| view.refused(chip, cx));
                }
            }
        }
        cx.notify();
    }

    fn refuse(&mut self, why: String, cx: &gpui::App) {
        self.refused = self.address.read(cx).text(cx);
        self.error = (!why.is_empty()).then(|| why.into());
    }

    /// `Err` says why `text` went nowhere; empty, when there was nothing in it.
    fn follow_prefix(
        &mut self,
        prefix: Prefix,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        match prefix {
            Prefix::Search(_) if text.is_empty() => return Err(String::new()),
            Prefix::Search(engine) => {
                self.open_address(search_url(&engine.url, text), text, window, cx);
            }
            Prefix::Settings => {
                let hits = settings_search::find(text);
                let hit = hits
                    .iter()
                    .map(|hit| hit.entry)
                    .find(|e| super::settings::offers(e));
                if hit.is_none() && !text.is_empty() {
                    return Err("No matching settings.".into());
                }
                // It was for the settings, and not an address to come back to.
                self.restore_address(window, cx);
                self.go_to(Target::Settings(hit), window, cx);
            }
            Prefix::Chromium => {
                let engine = search_engine(self.endpoint.state_dir.as_deref());
                let url = (!text.is_empty()).then(|| submission_url(text, &engine));
                let url = url.transpose().map_err(|error| error.to_string())?;
                self.address.update(cx, |view, cx| {
                    view.reset(cx);
                    let entered = view.text(cx);
                    view.submitted(&entered);
                });
                self.go_to(Target::NewTab(url), window, cx);
            }
            Prefix::WebKit => return Err("Only the Mac app has WebKit tabs.".into()),
        }
        Ok(())
    }

    /// Goes where a suggestion leads, if the list still has it.
    pub(super) fn pick(
        &mut self,
        suggestion: &Suggestion,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let view = self.address.read(cx);
        if !view.contains(suggestion, cx) {
            return;
        }
        let text = view.text(cx);
        self.address.update(cx, |view, cx| view.dismiss(cx));
        match suggestion {
            Suggestion::Tab { tab, .. } => {
                self.restore_address(window, cx);
                self.go_to(Target::OwnTab(tab.clone()), window, cx);
            }
            Suggestion::History { url, .. } | Suggestion::Search { url, .. } => {
                self.open_address(url.clone(), &text, window, cx);
            }
            Suggestion::Setting { entry, .. } => {
                self.restore_address(window, cx);
                self.go_to(Target::Settings(Some(entry)), window, cx);
            }
            Suggestion::Prefix(prefix) => self.accept_prefix(prefix.clone(), window, cx),
        }
        cx.notify();
    }

    fn accept_prefix(&mut self, prefix: Prefix, window: &mut Window, cx: &mut Context<Self>) {
        self.address
            .update(cx, |view, cx| view.accept_prefix(prefix, window, cx));
        self.suggest(window, cx);
    }

    /// Looks for suggestions for what the person typed: open tabs and settings
    /// at once, history and the search engine's when they answer.
    fn suggest(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // The field reports a change after Enter as well.
        if self.error.is_some() && self.refused == self.address.read(cx).text(cx) {
            return;
        }
        self.error = None;
        self.sync_home(cx);
        let dir = self.endpoint.state_dir.clone();
        let requests = self.address.update(cx, |view, cx| {
            view.dismiss(cx);
            view.begin_edit(dir.as_deref(), window, cx)
        });
        cx.notify();
        let Some(requests) = requests else { return };
        let mut remote = None;
        let mut remote_task = None;
        if let Some((url, query)) = requests.remote {
            let engine = remote.insert(Remote::new(Some(url), self.tasks.clone()));
            remote_task = engine.request(&query).map(|asked| {
                cx.spawn(async move |this, cx| {
                    if let Ok(queries) = asked.await {
                        let update = SuggestionUpdate::Queries(queries);
                        this.update(cx, |view, cx| view.refresh_suggestions(update, cx))
                            .ok();
                    }
                })
            });
        }
        let history = requests.history.map(|query| {
            let (endpoint, tasks) = (self.endpoint.clone(), self.tasks.clone());
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(suggest::DEBOUNCE).await;
                let read = tasks.spawn(async move {
                    history::change(&endpoint, Change::None, Some(&query)).await
                });
                if let Ok(Ok(entries)) = read.await {
                    let update = SuggestionUpdate::History(entries);
                    this.update(cx, |view, cx| view.refresh_suggestions(update, cx))
                        .ok();
                }
            })
        });
        let tabs = self.own.read(cx).rows().to_vec();
        let shown = self.shown.clone();
        self.address.update(cx, |view, cx| {
            let facts = suggestion_facts(&tabs, shown.as_ref(), dir.as_deref());
            view.show_edit(facts, history, remote_task, remote, cx);
        });
    }

    fn refresh_suggestions(&self, update: SuggestionUpdate, cx: &mut Context<Self>) {
        if self.address.read(cx).has_edit() {
            let tabs = self.own.read(cx).rows().to_vec();
            let dir = self.endpoint.state_dir.clone();
            let shown = self.shown.clone();
            self.address.update(cx, |view, cx| {
                let facts = suggestion_facts(&tabs, shown.as_ref(), dir.as_deref());
                view.refresh(facts, update, cx);
            });
        }
    }

    /// The keys of the address field that its input would take: the arrows,
    /// Escape, and what accepts or clears a prefix.
    fn intercept_keys(window: &Window, cx: &mut Context<Self>) -> Subscription {
        let this = cx.weak_entity();
        let id = window.window_handle().window_id();
        cx.intercept_keystrokes(move |event, window, cx| {
            if window.window_handle().window_id() != id || event.keystroke.modifiers.modified() {
                return;
            }
            let key = event.keystroke.key.as_str();
            let taken = this.update(cx, |view, cx| view.address_key(key, window, cx));
            if matches!(taken, Ok(true)) {
                cx.stop_propagation();
            }
        })
    }

    fn address_key(&mut self, key: &str, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let known = ["up", "down", "escape", "tab", "space", "backspace"];
        let view = self.address.read(cx);
        if !known.contains(&key) || !view.has_focus(window, cx) {
            return false;
        }
        if matches!(key, "tab" | "space") {
            let prefix = view.prefix_to_accept(key == "tab", cx);
            let accepts = prefix.is_some();
            if let Some(prefix) = prefix {
                self.accept_prefix(prefix, window, cx);
            }
            return accepts;
        }
        if view.prefix_clears_on(key, cx) {
            self.address.update(cx, |view, cx| view.reset(cx));
            return true;
        }
        if key == "backspace" {
            return false;
        }
        let listed = !view.rows().0.is_empty();
        let prefixed = view.is_prefixed(cx);
        if key == "escape" {
            if listed {
                self.address.update(cx, |view, cx| view.dismiss(cx));
            } else {
                self.error = None;
                self.restore_address(window, cx);
                if !self.shows_home(cx) {
                    self.focus_page(window, cx);
                }
            }
            cx.notify();
            return true;
        }
        let down = key == "down";
        if listed {
            self.address.update(cx, |view, cx| view.step(down, cx));
            if let Some(at) = self.address.read(cx).rows().1 {
                self.suggestions.scroll_to_item(at);
            }
            return true;
        }
        if prefixed || !self.shows_home(cx) {
            return false;
        }
        self.sync_home(cx);
        self.home.update(cx, |view, cx| view.step(down, cx))
    }

    /// The window's shortcuts, which neither the page nor a field gets. Those
    /// for the address are the page's while an agent has it, and Ctrl+W always
    /// is in an agent's tab.
    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let agent = self.agent().cloned();
        let taken = (agent.as_ref())
            .is_some_and(|page| page.update(cx, |page, cx| page.switch_control(event, window, cx)));
        if taken {
            cx.stop_propagation();
            return;
        }
        // An open capture has all the others.
        if (agent.as_ref()).is_some_and(|page| !page.read(cx).notes.viewer_is_closed()) {
            return;
        }
        if self.switch_card_keys(event, window, cx) {
            cx.stop_propagation();
            return;
        }
        let stroke = &event.keystroke;
        let control = stroke.modifiers == Modifiers::control();
        // A screen has no tab and no address to act on.
        let page = self.screen.is_none();
        let forward = tab_shortcut(stroke).filter(|_| page);
        let address = address_shortcut(stroke).filter(|_| page).filter(|_| {
            (agent.as_ref()).is_none_or(|page| page.read(cx).lends_shortcuts(window, cx))
        });
        let named = control
            && match stroke.key.as_str() {
                "t" | "," => true,
                "w" => page && agent.is_none(),
                _ => false,
            };
        if !named && forward.is_none() && address.is_none() {
            return;
        }
        cx.stop_propagation();
        // One press is one tab. A notice moves the agent's page, so not while
        // the mouse holds something in it. After a click of another button the
        // window can miss the release, and then the keys would stay dead.
        let drags = agent.is_some_and(|page| {
            let press = page.read(cx).press.as_ref();
            press.is_some_and(|press| !press.other_button_released)
        });
        if event.is_held || drags {
            return;
        }
        match (stroke.key.as_str(), forward, address) {
            (_, Some(forward), _) => self.select_neighbor(forward, window, cx),
            (_, _, Some(Shortcut::EditAddress)) => self.focus_address(true, window, cx),
            (_, _, Some(Shortcut::Go(input))) => self.travel(input, window, cx),
            ("t", ..) => self.go_to(Target::NewTab(None), window, cx),
            ("w", ..) => {
                // The tab behind the start page of a new one is not on show.
                if let Some(tab) = self.shown.clone().filter(|_| !self.expecting) {
                    self.close_tab(&tab, window, cx);
                }
            }
            _ => self.go_to(Target::Settings(None), window, cx),
        }
    }

    /// F6 goes to the card that tells of a file, and back. No page gets that
    /// key anyway.
    fn switch_card_keys(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if event.keystroke.key != "f6" || event.keystroke.modifiers.modified() {
            return false;
        }
        let card = |files: &&Entity<Files>| files.read(cx).has_card();
        let card = self.cards(cx).iter().find(card).cloned();
        // A dialog can have them after its card went.
        let has_keys = self.card_has_keys(window, cx);
        if card.is_none() && !has_keys {
            return false;
        }
        if event.is_held {
            return true;
        }
        if has_keys {
            self.take_back(window, cx);
        } else if let Some(files) = card {
            self.leaves_card_for = None;
            let root = self.lend_to_card(window, cx);
            files.update(cx, |files, cx| files.take_keys(root, window, cx));
        }
        true
    }

    /// What has the keys now lets go of them for a card. The view of the whole
    /// window, if it is to get them back.
    fn lend_to_card(&mut self, window: &Window, cx: &mut Context<Self>) -> Option<FocusHandle> {
        if let Some(page) = self.typed_page().cloned() {
            page.update(cx, |page, cx| page.lend_keys(cx));
        }
        let address = self.address.read(cx);
        let in_address = address.has_focus(window, cx);
        let typed = in_address && address.is_edited(cx);
        self.address_waits = typed.then(|| address.prefix().cloned());
        // Not back to a button: the next Enter would press it.
        let notes = |page: &Entity<WatchWindow>| page.read(cx).notes.has_keys(window, cx);
        let writes = in_address || self.agent().is_some_and(notes);
        writes.then(|| self.focus.clone())
    }

    /// Takes the keys back from a card, to where they were before.
    fn take_back(&self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.leave_card(window, cx) {
            self.focus_page(window, cx);
        }
    }

    /// The system's dialog comes up a moment after the answer that asks for it.
    /// Until it closes, what the person types is for it.
    fn follow_dialogs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for files in self.cards(cx).to_vec() {
            if files.update(cx, |files, _| files.wants_keys()) {
                // The person is at the dialog now, whatever tab comes.
                self.leaves_card_for = None;
                if !self.card_has_keys(window, cx) {
                    self.lend_to_card(window, cx);
                }
                let root = Some(self.focus.clone());
                files.update(cx, |files, cx| files.hold_keys(root, window, cx));
            } else if files.read(cx).holds_for_nothing(window) {
                self.take_back(window, cx);
            }
        }
    }

    /// Whose questions the window can show a card of.
    fn cards<'a>(&'a self, cx: &'a gpui::App) -> &'a [Entity<Files>] {
        match &self.showing {
            Showing::Home => &[],
            Showing::Own => std::slice::from_ref(&self.files),
            Showing::Agent(page) => &page.read(cx).files,
        }
    }

    fn card_has_keys(&self, window: &Window, cx: &gpui::App) -> bool {
        let mut cards = self.cards(cx).iter();
        cards.any(|files| files.read(cx).has_keys(window))
    }

    /// Gives the keys back to what had them before a card. `false` if no card has
    /// them from there.
    fn leave_card(&self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let cards = self.cards(cx).to_vec();
        let mut cards = cards.iter();
        cards.any(|files| files.update(cx, |files, cx| files.give_back(window, cx)))
    }

    fn key_in_page(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.page_has_keys(window, cx) {
            self.escape_load(event, window, cx);
        }
    }

    /// Escape stops the load of the person's tab. The page itself hears of that
    /// only once the browser answered, up to a second later.
    fn escape_load(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        // A held one was for what it closed over the page.
        if event.keystroke.key != "escape" || event.is_held {
            return;
        }
        let covered = self.page.as_ref().is_none_or(|page| {
            let page = page.read(cx);
            page.popup.is_some() || !page.composer.marked().is_empty()
        });
        if !covered && self.loads(cx) && self.can_go(&DriveInput::Stop, cx) {
            cx.stop_propagation();
            self.go(DriveInput::Stop, window, cx);
        }
    }

    /// From a button of the window the agent's page hears of the keys, too: it
    /// takes Escape for what is open over it. So does a screen, which closes.
    fn key_for_page(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.key_for_screen(event, window, cx);
        if let Some(page) = self.agent().cloned()
            && !page.read(cx).focus.contains_focused(window, cx)
        {
            page.update(cx, |page, cx| page.key_down(event, window, cx));
        }
        // One that ended an edit of the address gave the page the keys.
        let elsewhere = !self.address.read(cx).has_focus(window, cx);
        if self.agent().is_none() && elsewhere && !self.page_has_keys(window, cx) {
            self.escape_load(event, window, cx);
        }
    }

    fn key_up_for_page(&mut self, event: &KeyUpEvent, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(page) = self.agent().cloned()
            && !page.read(cx).focus.contains_focused(window, cx)
        {
            page.update(cx, |page, _| page.key_up(event));
        }
    }

    /// Goes that way, if the shown tab can.
    pub(super) fn travel(
        &mut self,
        input: DriveInput,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.can_go(&input, cx) {
            self.go(input, window, cx);
        }
    }

    /// Whether the shown tab has a page to go to that way. Nobody knows that of
    /// an agent's.
    pub(super) fn can_go(&self, input: &DriveInput, cx: &gpui::App) -> bool {
        if let Some(page) = self.agent() {
            return page.read(cx).can_drive();
        }
        // The start page apart from any tab has nowhere to go.
        let own = matches!(self.showing, Showing::Own).then(|| self.own.read(cx));
        let Some(row) = own.and_then(|own| own.frame().active()) else {
            return false;
        };
        let dialog = self.page.as_ref().is_some_and(|page| {
            let page = page.read(cx);
            page.ended.is_none() && page.control.dialog.is_some()
        });
        !dialog
            && match input {
                _ if self.expecting => false,
                DriveInput::Back => row.can_go_back,
                DriveInput::Forward => row.can_go_forward,
                _ => !self.shows_home(cx),
            }
    }

    fn sidebar_event(
        &mut self,
        _: &Entity<PageSidebar>,
        event: &SidebarEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target = match event {
            SidebarEvent::Home => Target::Home,
            SidebarEvent::Tabs(TabsEvent::NewTab) => Target::NewTab(None),
            SidebarEvent::Tabs(TabsEvent::Tab(target, action)) => match action {
                TabAction::Select => Target::OwnTab(target.tab.clone()),
                TabAction::Close(_) => return self.close_tab(&target.tab, window, cx),
                // Nothing is in a menu yet.
                TabAction::Menu(_) => return,
            },
            // There is one engine.
            SidebarEvent::Tabs(TabsEvent::EngineMenu(_)) => return,
            SidebarEvent::Watch { session, tab } => {
                let (tasks, svg) = (self.tasks.clone(), self.svg.clone());
                let made = Some(session.created_ms);
                let link = Link::new(&self.endpoint, &session.id, made, tasks, svg);
                Target::Tab(link.into(), tab.clone())
            }
            SidebarEvent::WatchOnServer(on) => {
                let servers = self.sidebar.read(cx).servers().read(cx).servers().clone();
                let (tasks, svg) = (self.tasks.clone(), self.svg.clone());
                let link = Link::on_server(on, servers, &self.endpoint, tasks, svg);
                Target::Tab(link.into(), on.tab.clone())
            }
            SidebarEvent::Ask(change) => {
                self.asks.send((self.connection, change.clone())).ok();
                return;
            }
            SidebarEvent::History { by_keys } => Target::History { by_keys: *by_keys },
            SidebarEvent::Usage => Target::Usage,
            SidebarEvent::Settings => Target::Settings(None),
            SidebarEvent::Left => return self.focus_page(window, cx),
        };
        self.go_to(target, window, cx);
    }

    /// Whether the person did nothing since the list opened on `server`.
    pub(super) fn rests_on(&self, server: &Chosen, cx: &gpui::App) -> bool {
        matches!(self.showing, Showing::Home)
            && self.screen.is_none()
            && !self.address.read(cx).is_edited(cx)
            && self.sidebar.read(cx).rests_on(server, cx)
    }

    /// Gives the sidebar what it shows of the person's tabs and the agent's.
    fn sync_sidebar(&self, narrow: bool, window: Pixels, cx: &mut Context<Self>) {
        let own = self.own.read(cx);
        let shown = self.wanted.as_ref().or(self.shown.as_ref());
        let reopening = own.is_reopening();
        let rows = own.rows().iter();
        let rows = rows.filter(|row| !(reopening && own.is_closing(&row.tab)));
        let rows = rows.map(|row| {
            let active = !self.expecting && shown == Some(&row.tab);
            let opens = reopening && active;
            TabItem {
                // The person has all of these, always.
                held: false,
                asks: self.files.read(cx).asks(&row.tab),
                loading: row.loading || opens,
                ..TabItem::of_window(row, None, own.sleeps(&row.tab) && !opens, active)
            }
        });
        let rows = rows.collect();
        let watched = self.agent().map(|page| {
            let page = page.read(cx);
            let named = page.tabs.iter().flatten().map(|tab| NamedTab {
                tab: Tab(tab.id.clone()),
                label: tab.label.clone().into(),
                asks: page.asks_for_files(&tab.id, cx),
            });
            Watched {
                server: page.link.server.as_ref().map(|on| on.id),
                session: page.link.session.clone(),
                made: page.link.created_ms(),
                tab: Tab(sessions::canonical(&page.tab.0)),
                tabs: named.collect(),
            }
        });
        let screen = self.screen.as_ref();
        let facts = SidebarFacts {
            opening: self.expecting,
            home: screen.is_none() && matches!(self.showing, Showing::Home),
            settings: self.endpoint.state_dir.is_some(),
            narrow,
            window,
            screen: screen.map_or(OpenScreen::None, |open| open.in_sidebar(cx)),
        };
        self.sidebar
            .update(cx, |view, cx| view.show(rows, watched, facts, cx));
    }

    /// Why something did not work, with a button that takes it away.
    fn notice(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        // What befell the person's tabs does not concern an agent's.
        let own = self.agent().is_none().then(|| self.own.read(cx));
        let failed = own.and_then(OwnTabs::error);
        let exit = own.and_then(|own| own.frame().browser_exit_message());
        let why = (self.error.clone())
            .or_else(|| failed.map(|why| why.to_owned().into()))
            .or_else(|| exit.map(Into::into))?;
        let closes = self.error.is_some() || failed.is_some();
        // By its message: a press closes no other that came meanwhile.
        let close = Button::new(SharedString::from(format!("close-notice-{why}")))
            .ghost()
            .xsmall()
            .icon(IconName::Close)
            .accessibility_label("Close message")
            .on_click(cx.listener(|view, _, _, cx| {
                if view.error.take().is_none() && view.agent().is_none() {
                    view.own.update(cx, |own, cx| own.clear_error(cx));
                }
                cx.notify();
            }));
        let line = div()
            .debug_selector(|| "notice".into())
            .flex_none()
            .px(theme::ui(12.))
            .py(theme::ui(8.))
            .flex()
            .gap(theme::ui(8.))
            .border_b_1()
            .border_color(theme::LINE)
            .text_color(theme::NEGATIVE)
            .child(div().flex_1().min_w_0().child(why))
            .when(closes, |line| line.child(close));
        Some(line)
    }
}

/// Whether this window can follow a suggestion.
fn offered(suggestion: &Suggestion) -> bool {
    match suggestion {
        Suggestion::Setting { entry, .. } => super::settings::offers(entry),
        Suggestion::Prefix(prefix) => *prefix != Prefix::WebKit,
        _ => true,
    }
}

/// `shown` is the one of these tabs that is on show, which is not suggested.
fn suggestion_facts<'a>(
    tabs: &'a [TabRow],
    shown: Option<&'a Tab>,
    dir: Option<&'a std::path::Path>,
) -> SuggestionFacts<'a> {
    SuggestionFacts {
        tabs,
        active: shown,
        preferences: dir,
    }
}

/// The address of an agent's tab as the field shows it, and an edit of it
/// begins.
fn editable(url: &str) -> String {
    match url.len() > MAX_ADDRESS {
        true => String::new(),
        false => readable(url),
    }
}

/// `url` as the toolbar shows it.
pub(super) fn readable(url: &str) -> String {
    match url {
        "about:blank" => String::new(),
        url => url.chars().take(MAX_ADDRESS).map(visible_char).collect(),
    }
}

/// The keys that switch tabs in a browser on Linux: `Some(true)` for the next
/// tab, `Some(false)` for the one before. The page never gets them.
fn tab_shortcut(stroke: &Keystroke) -> Option<bool> {
    let modifiers = stroke.modifiers;
    if !modifiers.control || modifiers.alt || modifiers.platform {
        return None;
    }
    match (stroke.key.as_str(), modifiers.shift) {
        ("tab", shift) => Some(!shift),
        ("pagedown", false) => Some(true),
        ("pageup", false) => Some(false),
        _ => None,
    }
}

#[derive(Debug, PartialEq)]
enum Shortcut {
    EditAddress,
    Go(DriveInput),
}

/// A browser's own shortcuts, which the page does not get.
fn address_shortcut(stroke: &Keystroke) -> Option<Shortcut> {
    let modifiers = stroke.modifiers;
    if modifiers.shift || modifiers.platform {
        return None;
    }
    match (stroke.key.as_str(), modifiers.control, modifiers.alt) {
        ("l", true, false) => Some(Shortcut::EditAddress),
        ("r", true, false) | ("f5", false, false) => Some(Shortcut::Go(DriveInput::Reload)),
        ("left", false, true) => Some(Shortcut::Go(DriveInput::Back)),
        ("right", false, true) => Some(Shortcut::Go(DriveInput::Forward)),
        _ => None,
    }
}

impl Render for BrowserWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let width = content_size(window).width;
        let narrow = width < theme::ui(NARROW_BELOW);
        let sidebar = PageSidebar::width(narrow);
        self.draw_composition(window, cx);
        if self.address_waits.is_some() && !self.card_has_keys(window, cx) {
            self.address_waits = None;
            if !self.address.read(cx).has_focus(window, cx) {
                self.restore_address(window, cx);
            }
        }
        if let Some(page) = self.agent() {
            let link = &page.read(cx).link;
            let server = link.server.as_ref().map(|on| on.id);
            let ends = self.sidebar.read(cx).ends(server, &link.session, cx);
            page.update(cx, |page, _| {
                page.beside = sidebar;
                // Not under a press: the page moves with the line.
                if page.press.is_none() {
                    page.session_ends = ends;
                }
            });
        }
        self.sync_sidebar(narrow, width, cx);
        let area = self.area.clone();
        let measured = canvas(move |bounds, _, _| area.set(bounds.size), |_, (), _, _| {});
        let below = match self.agent().or(self.page.as_ref()) {
            _ if self.shows_home(cx) => Some(self.home.clone().into_any_element()),
            page => page.cloned().map(IntoElement::into_any_element),
        };
        // An agent's page draws the questions about its files itself.
        let files = matches!(self.showing, Showing::Own).then(|| self.files.clone());
        let viewer = (self.agent()).and_then(|page| page.read(cx).capture_viewer());
        let cards = self.cards(cx).iter();
        let holders: Vec<_> = cards.map(|files| files.read(cx).key_holder()).collect();
        let beside = div().flex_1().min_w_0().h_full().flex().flex_col();
        div()
            .relative()
            .size_full()
            .flex()
            .bg(theme::BG)
            .text_color(theme::FG)
            .text_size(theme::ui(theme::TEXT_SM))
            .track_focus(&self.focus)
            .capture_key_down(cx.listener(Self::key_down))
            .on_key_down(cx.listener(Self::key_for_page))
            .on_key_up(cx.listener(Self::key_up_for_page))
            .on_mouse_down(
                MouseButton::Navigate(NavigationDirection::Back),
                cx.listener(|view, _, window, cx| view.travel(DriveInput::Back, window, cx)),
            )
            .on_mouse_down(
                MouseButton::Navigate(NavigationDirection::Forward),
                cx.listener(|view, _, window, cx| view.travel(DriveInput::Forward, window, cx)),
            )
            // Tab goes from the page to what is over it, then to the sidebar.
            .child(
                div()
                    .tab_group()
                    .tab_index(2)
                    .flex_none()
                    .h_full()
                    .child(self.sidebar.clone()),
            )
            .child(match &self.screen {
                Some(open) => beside.tab_group().tab_index(1).child(open.view()),
                None => beside
                    .child(
                        div()
                            .tab_group()
                            .tab_index(1)
                            .flex_none()
                            .child(self.toolbar(width - sidebar, window, cx)),
                    )
                    .children(self.notice(cx))
                    .child(
                        div()
                            .debug_selector(|| "page-area".into())
                            // Not around the address: a key that ends its edit
                            // is not for the page.
                            .capture_key_down(cx.listener(Self::key_in_page))
                            .relative()
                            .flex_1()
                            .min_h_0()
                            .child(measured.absolute().inset_0())
                            .children(below)
                            .children(files),
                    ),
            })
            .children(viewer)
            .children(holders)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use clast_browser_kit::tab_control::Command;
    use clast_browser_kit::tabs::Load;
    use clast_browser_sdk::{AppAnswer, AppRequestEnd, AppWant, Event, SessionInfo};
    use gpui::{EntityInputHandler as _, TestAppContext, VisualTestContext, point};
    use gpui_component::Root;
    use tokio::sync::{mpsc, watch};

    use super::super::files::News;
    use super::super::leave::CLOSED_MEANWHILE;
    use super::super::own::tests::Asked;
    use super::super::saved_tabs::{SavedTab, SavedTabs};
    use super::super::screens::Screen;
    use super::super::session_tabs::SessionTab;
    use super::super::tests::{asked, empty_page, frame};
    use super::super::{Connection, Control, Feed};
    use super::*;
    use crate::search_engines::{self, Fields};
    use crate::ui::press_keys;
    use crate::{DevServers, Frame};

    struct Opened<'a> {
        view: Entity<BrowserWindow>,
        asked: Asked,
        state: tempfile::TempDir,
        cx: &'a mut VisualTestContext,
    }

    /// The window with `urls` open in tabs `t0`, `t1` and so on, the first one
    /// shown. No service answers.
    fn open<'a>(cx: &'a mut TestAppContext, urls: &[&str]) -> Opened<'a> {
        let state = tempfile::tempdir().unwrap();
        let (view, state, cx) = start_in(state, Some(Target::OwnTabs), cx);
        let own = view.read_with(cx, |view, _| view.own.clone());
        let asked = own.update(cx, |own, cx| {
            own.pretend(
                |frame| {
                    for (at, url) in urls.iter().enumerate() {
                        arrive(frame, &format!("t{at}"), url);
                    }
                },
                cx,
            )
        });
        cx.run_until_parked();
        Opened {
            view,
            asked,
            state,
            cx,
        }
    }

    /// The app starts with what `state` holds.
    fn start_in(
        state: tempfile::TempDir,
        first: Option<Target>,
        cx: &mut TestAppContext,
    ) -> (
        Entity<BrowserWindow>,
        tempfile::TempDir,
        &mut VisualTestContext,
    ) {
        cx.update(crate::ui::init);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let endpoint = Endpoint {
            socket: state.path().join("none"),
            state_dir: Some(state.path().to_owned()),
            token: None,
            host_token: None,
        };
        let svg = cx.update(|cx| cx.svg_renderer());
        let mut view = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let own = cx.new(|cx| {
                let tasks = runtime.handle().clone();
                BrowserWindow::new(endpoint, tasks, svg, first, window, cx)
            });
            view = Some(own.clone());
            Root::new(own, window, cx)
        });
        // Dropping it here would end tasks of the window still open.
        std::mem::forget(runtime);
        cx.simulate_resize(gpui::size(gpui::px(960.), gpui::px(650.)));
        cx.run_until_parked();
        (view.unwrap(), state, cx)
    }

    /// A tab opens and shows the page at `url`.
    fn arrive(frame: &mut Frame, id: &str, url: &str) {
        frame.opened(Tab(id.into()));
        frame.apply(&Event::NavigationCommitted {
            tab: id.into(),
            url: url.into(),
        });
    }

    impl Opened<'_> {
        fn change(&mut self, change: impl FnOnce(&mut Frame)) {
            let own = self.view.read_with(self.cx, |view, _| view.own.clone());
            own.update(self.cx, |own, cx| own.change(change, cx));
            self.cx.run_until_parked();
        }

        /// What the shown page is asked for from now on.
        fn page_commands(&mut self) -> mpsc::UnboundedReceiver<Command> {
            let (send, sent) = mpsc::unbounded_channel();
            self.view.update(self.cx, |view, cx| {
                let page = view.page.clone().expect("a page");
                page.update(cx, |page, _| page.send = send);
            });
            sent
        }

        fn enter(&mut self, text: &str) {
            let input = self
                .view
                .read_with(self.cx, |view, cx| view.address.read(cx).input().clone());
            self.cx.simulate_keystrokes("ctrl-l");
            input.update_in(self.cx, |input, window, cx| {
                input.select_all(window, cx);
                input.replace_text_in_range(None, text, window, cx);
            });
            self.cx.run_until_parked();
        }

        fn address(&mut self) -> String {
            self.view.read_with(self.cx, |view, cx| {
                view.address.read(cx).text(cx).to_string()
            })
        }

        fn screen(&mut self) -> &'static str {
            self.view.read_with(self.cx, |view, _| {
                match view.screen.as_ref().map(|open| &open.screen) {
                    Some(Screen::Settings(_)) => "settings",
                    Some(Screen::History(_)) => "history",
                    Some(Screen::Usage(_)) => "usage",
                    None => "",
                }
            })
        }

        fn has_screen(&mut self) -> bool {
            (self.view).read_with(self.cx, |view, _| view.screen.is_some())
        }

        fn has_page(&mut self) -> bool {
            self.view.read_with(self.cx, |view, _| view.page.is_some())
        }

        fn answer(&mut self, command: TabCommand, error: Option<&str>) {
            let own = self.view.read_with(self.cx, |view, _| view.own.clone());
            own.update(self.cx, |own, cx| own.answer(command, error, cx));
            self.cx.run_until_parked();
        }

        /// The tab the person asked for opens, blank.
        fn open_arrives(&mut self, id: &str) {
            self.change(|frame| {
                arrive(frame, id, "about:blank");
                frame.tabs.select(&Tab(id.into()));
            });
            self.answer(TabCommand::Open(None), None);
        }

        /// The app shows something else, and later these tabs again.
        fn come_back(&mut self, meanwhile: impl FnOnce(&mut Self), to: Target) {
            let old = self.view.clone();
            self.cx.update(|window, cx| {
                let other = cx.new(|_| gpui::Empty);
                window.replace_root(cx, |window, cx| Root::new(other, window, cx));
            });
            self.cx.run_until_parked();
            let link = old.read_with(self.cx, |view, _| {
                (view.endpoint.clone(), view.tasks.clone(), view.svg.clone())
            });
            // The window takes what the tabs tell, so it has to be gone.
            old.update(self.cx, |view, _| view._subscriptions.clear());
            meanwhile(self);
            let view = self.cx.update(|window, cx| {
                let (endpoint, tasks, svg) = link;
                let view =
                    cx.new(|cx| BrowserWindow::new(endpoint, tasks, svg, Some(to), window, cx));
                let shown = view.clone();
                window.replace_root(cx, |window, cx| Root::new(shown, window, cx));
                view
            });
            self.view = view;
            self.cx.run_until_parked();
        }

        fn loads(&mut self) -> u64 {
            self.view.read_with(self.cx, |view, cx| {
                let page = view.page.as_ref().expect("a page");
                page.read(cx).loads.count
            })
        }

        fn shows_home(&mut self) -> bool {
            self.view.read_with(self.cx, |view, cx| view.shows_home(cx))
        }

        fn page_has_keys(&mut self) -> bool {
            self.view
                .update_in(self.cx, |view, window, cx| view.page_has_keys(window, cx))
        }
    }

    /// Where the page was sent, if anywhere.
    fn sent_to(sent: &mut mpsc::UnboundedReceiver<Command>) -> Vec<DriveInput> {
        std::iter::from_fn(|| sent.try_recv().ok())
            .filter_map(|command| match command {
                Command::Load { input, .. } => Some(input),
                _ => None,
            })
            .collect()
    }

    fn navigate(url: &str) -> DriveInput {
        DriveInput::Navigate { url: url.into() }
    }

    const ONE: &str = "https://one.test/";
    const TWO: &str = "https://two.test/";

    #[gpui::test]
    fn an_address_without_a_tab_opens_one_and_goes_there(cx: &mut TestAppContext) {
        let mut window = open(cx, &[]);
        assert!(!window.has_page());
        window.enter("one.test");
        window.cx.simulate_keystrokes("enter");
        assert_eq!(window.asked.commands(), [TabCommand::Open(None)]);
        window.open_arrives("t1");
        assert!(window.has_page());
        assert!(!window.shows_home(), "the start page is left at once");
        let loads = window.view.read_with(window.cx, |view, cx| {
            view.page.as_ref().unwrap().read(cx).loads.count
        });
        assert_eq!(loads, 1);
    }

    #[gpui::test]
    fn a_tab_left_before_its_address_went_out_is_sent_off(cx: &mut TestAppContext) {
        const THREE: &str = "https://three.test/";
        let mut window = open(cx, &[ONE, TWO]);
        let select = |window: &mut Opened, id: &str| {
            window.change(|frame| assert!(frame.tabs.select(&Tab(id.into()))));
        };
        let departing = |window: &mut Opened| {
            (window.view).read_with(window.cx, |view, cx| view.own.read(cx).departing())
        };
        // No task runs here, so nothing that is sent goes out.
        window.enter(THREE);
        window.cx.simulate_keystrokes("enter");
        select(&mut window, "t1");
        assert_eq!(departing(&mut window), ["t0"]);
        select(&mut window, "t0");
        assert!(departing(&mut window).is_empty(), "its page sends it there");
        assert_eq!(window.address(), THREE);
        assert_eq!(window.loads(), 1);
        select(&mut window, "t1");
        assert_eq!(departing(&mut window), ["t0"], "it still did not go");

        // The browser set out for it, so it is not sent there again.
        let own = window.view.read_with(window.cx, |view, _| view.own.clone());
        own.update(window.cx, |own, cx| own.starts("t0", THREE, cx));
        select(&mut window, "t0");
        assert_eq!(
            (departing(&mut window), window.loads()),
            (vec!["t0".into()], 0)
        );
        select(&mut window, "t1");
        select(&mut window, "t0");
        window.enter(TWO);
        window.cx.simulate_keystrokes("enter");
        assert!(
            departing(&mut window).is_empty(),
            "the person goes elsewhere"
        );
        assert_eq!(window.loads(), 1);
        select(&mut window, "t1");
        assert_eq!(departing(&mut window), ["t0"]);

        window.enter(THREE);
        window.cx.simulate_keystrokes("enter ctrl-w");
        assert_eq!(
            departing(&mut window),
            ["t0"],
            "a tab that closes goes nowhere"
        );
        let close = TabCommand::Close(Tab("t0".into()));
        own.update(window.cx, |own, cx| own.control(close, cx));
        assert!(departing(&mut window).is_empty());
    }

    #[gpui::test]
    fn a_tab_whose_driver_is_sending_it_is_not_sent_again(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE, TWO]);
        window.change(|frame| assert!(frame.tabs.select(&Tab("t1".into()))));
        let (own, tasks) = window
            .view
            .read_with(window.cx, |view, _| (view.own.clone(), view.tasks.clone()));
        own.update(window.cx, |own, _| {
            let driver = tasks.spawn(std::future::pending());
            let driven = own::Departure::driven(TWO.into(), driver);
            own.send_off(Tab("t0".into()), TWO.into(), Some(driven));
        });
        window.change(|frame| assert!(frame.tabs.select(&Tab("t0".into()))));
        let departing = own.read_with(window.cx, |own, _| own.departing());
        assert_eq!((departing, window.loads()), (vec!["t0".into()], 0));
        assert_eq!(window.address(), TWO, "before the browser says so");
        // The worker tells of the switch twice.
        window.answer(TabCommand::Select(Tab("t0".into())), None);
        assert_eq!(window.address(), TWO, "still");
        window.change(|frame| frame.tabs.tab_mut("t0").unwrap().loading = true);
        window.change(|frame| frame.tabs.tab_mut("t0").unwrap().loading = false);
        assert_eq!(window.address(), ONE, "it was stopped");
    }

    #[gpui::test]
    fn an_entered_address_stays_until_its_load_is_known(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE]);
        let title = |window: &mut Opened, title: &str| {
            window.change(|frame| frame.tabs.tab_mut("t0").unwrap().title = title.into());
        };
        window.enter(TWO);
        window.cx.simulate_keystrokes("enter");
        title(&mut window, "Busy");
        assert_eq!(window.address(), TWO, "the old page goes on");
        // A page that nothing loads after does not keep it.
        window.view.update(window.cx, |view, _| {
            let to = view.setting_out.as_mut().unwrap();
            to.since -= SETS_OUT_WITHIN;
        });
        title(&mut window, "Still here");
        assert_eq!(window.address(), ONE);
    }

    #[gpui::test]
    fn a_blank_tab_shows_the_start_page_again_unless_it_still_loads(cx: &mut TestAppContext) {
        let mut window = open(cx, &["about:blank", TWO]);
        let (own, tasks) = window
            .view
            .read_with(window.cx, |view, _| (view.own.clone(), view.tasks.clone()));
        // The second time as after an answer without a page.
        for loading in [true, false] {
            window.change(|frame| {
                assert!(frame.tabs.select(&Tab("t1".into())));
                frame.tabs.tab_mut("t0").unwrap().loading = loading;
            });
            own.update(window.cx, |own, _| {
                let driver = tasks.spawn(std::future::pending());
                let driven = own::Departure::driven(ONE.into(), driver);
                own.send_off(Tab("t0".into()), ONE.into(), Some(driven));
            });
            window.change(|frame| assert!(frame.tabs.select(&Tab("t0".into()))));
            assert_eq!(window.shows_home(), !loading);
        }
    }

    #[gpui::test]
    fn a_tab_that_still_loads_its_first_page_shows_where_it_goes(cx: &mut TestAppContext) {
        let mut window = open(cx, &["about:blank", TWO]);
        let own = window.view.read_with(window.cx, |view, _| view.own.clone());
        let switch = |window: &mut Opened, id: &str, loading| {
            window.change(|frame| {
                assert!(frame.tabs.select(&Tab(id.into())));
                frame.tabs.tab_mut("t0").unwrap().loading = loading;
            });
        };
        switch(&mut window, "t1", true);
        own.update(window.cx, |own, cx| own.starts("t0", ONE, cx));
        switch(&mut window, "t0", true);
        assert!(!window.shows_home() && window.page_has_keys());
        assert_eq!((window.address(), window.loads()), (ONE.into(), 0));
        let mut sent = window.page_commands();
        let stop = window.cx.debug_bounds("toolbar-Stop").unwrap().center();
        window.cx.simulate_click(stop, Modifiers::none());
        assert_eq!(sent_to(&mut sent), [DriveInput::Stop]);
        window.change(|_| {});
        assert!(window.shows_home(), "also before the browser says so");
        window.change(|frame| frame.tabs.tab_mut("t0").unwrap().loading = false);
        assert_eq!(window.address(), "");

        // The load of the tab's own blank page goes nowhere.
        own.update(window.cx, |own, cx| own.starts("t0", ONE, cx));
        own.update(window.cx, |own, cx| own.starts("t0", "about:blank", cx));
        switch(&mut window, "t1", true);
        switch(&mut window, "t0", true);
        assert!(window.shows_home());

        // The browser can say so once the person is back.
        own.update(window.cx, |own, cx| own.starts("t0", ONE, cx));
        assert!(!window.shows_home() && window.page_has_keys());
        assert_eq!(window.address(), ONE);
    }

    #[gpui::test]
    fn a_blank_tab_of_a_page_does_not_show_an_address_it_only_goes_to(cx: &mut TestAppContext) {
        let mut window = open(cx, &[TWO]);
        window.change(|frame| {
            arrive(frame, "t1", "about:blank");
            frame.tabs.select(&Tab("t1".into()));
            frame.tabs.tab_mut("t1").unwrap().loading = true;
        });
        let own = window.view.read_with(window.cx, |view, _| view.own.clone());
        own.update(window.cx, |own, cx| own.starts("t1", ONE, cx));
        window.cx.run_until_parked();
        assert_eq!(window.address(), "");
    }

    #[gpui::test]
    fn a_page_that_did_not_load_is_not_called_loaded(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE, TWO]);
        let state = |window: &mut Opened| {
            (window.view).read_with(window.cx, |view, cx| view.load_state(cx))
        };
        assert_eq!(state(&mut window), Some("Loaded"));
        let failed = |frame: &mut Frame| {
            frame.tabs.tab_mut("t0").unwrap().navigation_error = Some("No.".into());
        };
        window.change(failed);
        assert_eq!(state(&mut window), Some("Failed"));
        window.change(|frame| frame.tabs.tab_mut("t0").unwrap().loading = true);
        assert_eq!(state(&mut window), Some("Loading"));
        window.change(|frame| assert!(frame.tabs.select(&Tab("t1".into()))));
        assert_eq!(state(&mut window), Some("Loaded"), "another tab");
        window.change(|frame| {
            assert!(frame.tabs.select(&Tab("t0".into())));
            arrive(frame, "t0", ONE);
            frame.tabs.tab_mut("t0").unwrap().loading = false;
        });
        assert_eq!(state(&mut window), Some("Loaded"), "after a reload");
    }

    #[gpui::test]
    fn a_tab_without_its_page_says_why_until_the_person_closes_that(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE, TWO]);
        let why = "one.test refused the connection.";
        let says = |window: &mut Opened| {
            window.view.read_with(window.cx, |view, cx| {
                let page = view.page.as_ref().unwrap().read(cx);
                page.notice().map(|(_, why)| why.into_owned())
            })
        };
        let fails = |window: &mut Opened, why: Option<&str>| {
            let why = why.map(str::to_owned);
            window.change(|frame| frame.tabs.tab_mut("t0").unwrap().navigation_error = why);
        };
        let select = |window: &mut Opened, id: &str| {
            window.change(|frame| assert!(frame.tabs.select(&Tab(id.into()))));
        };
        // The reason comes after the failure.
        fails(&mut window, Some("Page did not load"));
        assert_eq!(says(&mut window), None);
        fails(&mut window, Some(why));
        assert_eq!(says(&mut window).as_deref(), Some(why));
        // The browser refuses the next address, and the error page stays.
        let page = window
            .view
            .read_with(window.cx, |view, _| view.page.clone());
        page.unwrap().update(window.cx, |page, _| {
            page.send_load(DriveInput::Navigate { url: "x:".into() });
            page.loads.failed(&(page.loads.count, "Refused.".into()));
        });
        assert_eq!(says(&mut window).as_deref(), Some("Refused."));
        select(&mut window, "t1");
        assert_eq!(says(&mut window), None, "another tab");
        select(&mut window, "t0");
        assert_eq!(says(&mut window).as_deref(), Some(why));
        let closes = |window: &mut Opened, meanwhile: fn(&mut WatchWindow)| {
            window.view.update(window.cx, |view, cx| {
                let page = view.page.clone().unwrap();
                page.update(cx, |page, cx| {
                    meanwhile(page);
                    page.close_notice(crate::watch_window::Notice::Load, cx);
                });
            });
            window.cx.run_until_parked();
        };
        closes(&mut window, |_| {});
        window.change(|_| {});
        assert_eq!(says(&mut window), None, "it stays closed");
        select(&mut window, "t1");
        select(&mut window, "t0");
        assert_eq!(says(&mut window), None, "also after another tab");
        // The tab goes somewhere else, and there it fails again.
        let own = window.view.read_with(window.cx, |view, _| view.own.clone());
        own.update(window.cx, |own, cx| own.starts("t0", ONE, cx));
        window.change(|frame| frame.tabs.tab_mut("t0").unwrap().loading = true);
        assert_eq!(says(&mut window), None, "it loads");
        window.change(|frame| frame.tabs.tab_mut("t0").unwrap().loading = false);
        assert_eq!(says(&mut window).as_deref(), Some(why));
        fails(&mut window, None);
        assert_eq!(says(&mut window), None);
        // The driver says so first, and the person closes that.
        own.update(window.cx, |own, cx| own.starts("t0", ONE, cx));
        closes(&mut window, |page| {
            let load = page.loads.next();
            page.loads.failed(&(load, "The same.".into()));
        });
        fails(&mut window, Some(why));
        assert_eq!(says(&mut window), None);
        // Or it says so only after they closed the reason.
        own.update(window.cx, |own, cx| own.starts("t0", ONE, cx));
        window.change(|_| {});
        assert_eq!(says(&mut window).as_deref(), Some(why));
        let page = window
            .view
            .read_with(window.cx, |view, _| view.page.clone());
        let load = page.unwrap().update(window.cx, |page, _| page.loads.next());
        closes(&mut window, |_| {});
        let page = window
            .view
            .read_with(window.cx, |view, _| view.page.clone());
        page.unwrap().update(window.cx, |page, _| {
            page.loads.failed(&(load, "The same.".into()));
        });
        assert_eq!(says(&mut window), None, "it stays closed");
    }

    #[gpui::test]
    fn a_tab_that_fails_while_another_is_on_show_says_why_later(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE, TWO]);
        window.enter("three.test");
        window.cx.simulate_keystrokes("enter");
        window.change(|frame| assert!(frame.tabs.select(&Tab("t1".into()))));
        let own = window.view.read_with(window.cx, |view, _| view.own.clone());
        let departing = own.read_with(window.cx, |own, _| own.departing());
        assert_eq!(departing, ["t0"], "it goes there meanwhile");
        let why = "three.test refused the connection.";
        own.update(window.cx, |own, cx| {
            own.starts("t0", "https://three.test/", cx)
        });
        window.change(|frame| {
            let row = frame.tabs.tab_mut("t0").unwrap();
            row.url = "https://three.test/".into();
            row.navigation_error = Some(why.into());
        });
        window.change(|frame| assert!(frame.tabs.select(&Tab("t0".into()))));
        let page = window
            .view
            .read_with(window.cx, |view, _| view.page.clone());
        let page = page.unwrap();
        let says = page.read_with(window.cx, |page, _| {
            page.notice().map(|(_, why)| why.into_owned())
        });
        assert_eq!(says.as_deref(), Some(why));
        assert_eq!(window.address(), "https://three.test/");
    }

    #[gpui::test]
    fn a_first_loads_address_is_back_after_an_edit_or_a_tab_that_did_not_open(
        cx: &mut TestAppContext,
    ) {
        let mut window = open(cx, &["about:blank", TWO]);
        let own = window.view.read_with(window.cx, |view, _| view.own.clone());
        window.change(|frame| frame.tabs.tab_mut("t0").unwrap().loading = true);
        own.update(window.cx, |own, cx| own.starts("t0", ONE, cx));
        window.cx.run_until_parked();
        assert_eq!(window.address(), ONE);
        window.enter("zzz");
        window.cx.simulate_keystrokes("escape");
        assert_eq!(window.address(), ONE);
        assert!(window.page_has_keys());

        window.cx.simulate_keystrokes("ctrl-t");
        assert!(window.shows_home());
        assert_eq!(window.address(), "");
        window.answer(TabCommand::Open(None), Some("No room."));
        assert!(!window.shows_home());
        assert_eq!(window.address(), ONE);
        window.cx.simulate_keystrokes("ctrl-t");
        window.enter("zzz");
        window.answer(TabCommand::Open(None), Some("No room."));
        assert_eq!(window.address(), "zzz", "what the person typed meanwhile");
    }

    #[gpui::test]
    fn an_address_still_to_be_sent_goes_before_an_older_one_on_its_way(cx: &mut TestAppContext) {
        const THREE: &str = "https://three.test/";
        let mut window = open(cx, &["about:blank", TWO]);
        window.enter(ONE);
        window.cx.simulate_keystrokes("enter");
        window.enter(THREE);
        window.cx.simulate_keystrokes("enter");
        window.change(|frame| assert!(frame.tabs.select(&Tab("t1".into()))));
        let own = window.view.read_with(window.cx, |view, _| view.own.clone());
        own.update(window.cx, |own, cx| own.starts("t0", ONE, cx));
        window.change(|frame| {
            assert!(frame.tabs.select(&Tab("t0".into())));
            frame.tabs.tab_mut("t0").unwrap().loading = true;
        });
        assert_eq!((window.address(), window.loads()), (THREE.into(), 1));
    }

    /// What a press of `keys` asks the page for, apart from its size.
    fn asks(
        window: &mut Opened,
        sent: &mut mpsc::UnboundedReceiver<Command>,
        keys: &str,
    ) -> Vec<Command> {
        window.cx.simulate_keystrokes(keys);
        let sent = std::iter::from_fn(|| sent.try_recv().ok());
        let asks = sent.filter(|sent| !matches!(sent, Command::View { .. } | Command::TakeControl));
        asks.collect()
    }

    fn stops(sent: &[Command]) -> bool {
        matches!(sent, [Command::Load { input, .. }] if *input == DriveInput::Stop)
    }

    #[gpui::test]
    fn escape_stops_a_load_from_the_moment_stop_shows(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE, TWO]);
        window.activate();
        let page = own_page(&mut window);
        let mut sent = window.page_commands();
        assert_eq!(asks(&mut window, &mut sent, "escape"), [], "nothing loads");
        window.enter("three.test");
        window.cx.simulate_keystrokes("enter");
        assert_eq!(sent_to(&mut sent), [navigate("https://three.test/")]);
        // The page hears of a load up to a second after the list.
        window.change(|frame| frame.tabs.tab_mut("t0").unwrap().loading = true);
        assert!(stops(&asks(&mut window, &mut sent, "escape")));
        for opening in [true, false] {
            page.update(window.cx, |page, _| {
                (page.control.opening, page.control.loading) = (opening, true);
            });
            assert!(stops(&asks(&mut window, &mut sent, "escape")));
        }
        // Also while the page is still being taken.
        page.update(window.cx, |page, _| page.control = Control::default());
        assert!(stops(&asks(&mut window, &mut sent, "escape")));

        window.enter("two");
        assert_eq!(asks(&mut window, &mut sent, "escape"), [], "the list goes");
        assert_eq!(asks(&mut window, &mut sent, "escape"), [], "then the edit");
        assert_eq!(window.address(), ONE);
        assert!(stops(&asks(&mut window, &mut sent, "escape")));

        // From a button of the window, too.
        window.view.update_in(window.cx, |view, window, cx| {
            view.focus_address(false, window, cx);
            window.focus_prev(cx);
            assert!(!view.address.read(cx).has_focus(window, cx));
            assert!(!view.page_has_keys(window, cx));
        });
        assert!(stops(&asks(&mut window, &mut sent, "escape")));
    }

    #[gpui::test]
    fn escape_for_what_lies_over_a_loading_page_leaves_the_load(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE]);
        window.activate();
        let page = own_page(&mut window);
        let mut sent = window.page_commands();
        window.change(|frame| frame.tabs.tab_mut("t0").unwrap().loading = true);
        page.update_in(window.cx, |page, window, cx| {
            page.pending = None;
            page.update_control(asked(true), window);
            cx.notify();
        });
        window.cx.run_until_parked();
        let started = Instant::now();
        while !page.read_with(window.cx, |page, _| page.can_answer()) {
            assert!(started.elapsed() < Duration::from_secs(20));
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(matches!(
            asks(&mut window, &mut sent, "escape")[..],
            [Command::Answer { accept: false, .. }]
        ));
        page.update(window.cx, |page, _| {
            page.pending = None;
            page.control.dialog = None;
        });
        // The repeats of the Escape that closed something.
        window.cx.update(|window, cx| {
            let held = KeyDownEvent {
                keystroke: Keystroke::parse("escape").unwrap(),
                is_held: true,
                prefer_character_input: false,
            };
            window.dispatch_event(gpui::PlatformInput::KeyDown(held), cx);
        });
        window.cx.run_until_parked();
        assert_eq!(asks(&mut window, &mut sent, ""), []);
        assert!(stops(&asks(&mut window, &mut sent, "escape")));
    }

    #[gpui::test]
    fn a_window_that_opens_a_tab_leaves_the_one_before_on_its_way(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE]);
        window.enter(TWO);
        window.cx.simulate_keystrokes("enter");
        let leave = |window: &mut Opened| {
            (window.view).update_in(window.cx, |view, window, cx| view.leave_page(window, cx));
        };
        window.come_back(leave, Target::NewTab(None));
        let own = window.view.read_with(window.cx, |view, _| view.own.clone());
        let departing = own.read_with(window.cx, |own, _| own.departing());
        assert_eq!(departing, ["t0"]);
        assert_eq!(window.address(), "", "the field is for the new tab");
    }

    #[gpui::test]
    fn a_new_tab_that_loads_its_blank_page_leaves_the_address_the_keys(cx: &mut TestAppContext) {
        let mut window = open(cx, &[]);
        window.cx.simulate_keystrokes("ctrl-t");
        let loads = |loading| {
            move |frame: &mut Frame| {
                arrive(frame, "t1", "about:blank");
                frame.tabs.tab_mut("t1").unwrap().loading = loading;
            }
        };
        window.change(loads(true));
        window.answer(TabCommand::Open(None), None);
        window.change(loads(true));
        window.change(loads(false));
        assert!(!window.has_page());
        let has_keys = window.view.update_in(window.cx, |view, window, cx| {
            view.address.read(cx).has_focus(window, cx)
        });
        assert!(has_keys);
    }

    #[gpui::test]
    fn the_page_gets_the_keys_after_the_blank_page_of_its_tab_loaded(cx: &mut TestAppContext) {
        let mut window = open(cx, &[]);
        window.enter(ONE);
        window.cx.simulate_keystrokes("enter");
        window.open_arrives("t0");
        // The load of the blank page, which ends after the person's began.
        for loading in [true, false] {
            window.change(|frame| frame.tabs.tab_mut("t0").unwrap().loading = loading);
        }
        window.change(|frame| frame.tabs.tab_mut("t0").unwrap().url = ONE.into());
        assert!(window.page_has_keys());
        assert_eq!(window.address(), ONE);
    }

    #[gpui::test]
    fn going_back_to_the_start_page_takes_the_keys_from_the_page(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE]);
        window.cx.simulate_keystrokes("ctrl-l escape");
        assert!(window.page_has_keys());
        window.change(|frame| arrive(frame, "t0", "about:blank"));
        assert!(!window.page_has_keys());
        assert_eq!(window.address(), "");
    }

    #[gpui::test]
    fn an_address_that_got_no_tab_stays_to_be_sent_again(cx: &mut TestAppContext) {
        let mut window = open(cx, &[]);
        window.enter("one.test");
        window.cx.simulate_keystrokes("enter");
        window.asked.commands();
        window.answer(TabCommand::Open(None), Some("No room."));
        assert!(window.cx.debug_bounds("notice").is_some());
        window.change(|_| {});
        assert_eq!(window.address(), "one.test");
        window.cx.simulate_keystrokes("enter");
        assert_eq!(window.asked.commands(), [TabCommand::Open(None)]);
        window.answer(TabCommand::Open(None), Some("No room."));
        window.change(|frame| arrive(frame, "t1", "about:blank"));
        assert_eq!(window.loads(), 0, "a later tab goes nowhere by itself");
    }

    #[gpui::test]
    fn a_new_tab_that_does_not_open_leaves_the_shown_one_where_it_is(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE]);
        window.enter("ch:two.test");
        window.cx.simulate_keystrokes("enter");
        assert_eq!(window.asked.commands(), [TabCommand::Open(None)]);
        assert!(window.shows_home(), "the new tab shows already");
        window.answer(TabCommand::Open(None), Some("No room."));
        assert!(!window.shows_home() && window.page_has_keys());
        assert_eq!(window.address(), ONE);
        let loads = window.view.read_with(window.cx, |view, cx| {
            view.page.as_ref().unwrap().read(cx).loads.count
        });
        assert_eq!(loads, 0, "the address was for the other tab");
    }

    #[gpui::test]
    fn an_address_typed_before_the_new_tab_is_open_is_for_that_tab(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE]);
        let mut old = window.page_commands();
        window.cx.simulate_keystrokes("ctrl-t");
        assert_eq!(window.asked.commands(), [TabCommand::Open(None)]);
        assert_eq!(window.address(), "");
        window.cx.simulate_input("two");
        window.open_arrives("t1");
        assert_eq!(window.address(), "two", "what was typed stays");

        window.cx.simulate_keystrokes("ctrl-t");
        window.enter("three.test");
        window.cx.simulate_keystrokes("enter");
        assert_eq!(window.asked.commands(), [TabCommand::Open(None)]);
        window.open_arrives("t2");
        let loads = window.view.read_with(window.cx, |view, cx| {
            view.page.as_ref().unwrap().read(cx).loads.count
        });
        assert_eq!(loads, 1);
        assert_eq!(sent_to(&mut old), []);
    }

    #[gpui::test]
    fn an_open_that_fails_leaves_what_the_person_is_typing(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE]);
        window.cx.simulate_keystrokes("ctrl-l escape ctrl-t");
        window.cx.simulate_input("two");
        window.answer(TabCommand::Open(None), Some("No room."));
        assert!(!window.page_has_keys());
        window.cx.simulate_input(" more");
        assert_eq!(window.address(), "two more");
    }

    #[gpui::test]
    fn an_address_for_a_new_tab_outlasts_a_look_at_something_else(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE]);
        window.cx.simulate_keystrokes("ctrl-t");
        window.enter("two.test");
        window.cx.simulate_keystrokes("enter");
        window.come_back(|_| {}, Target::OwnTabs);
        assert!(window.shows_home());
        assert_eq!(window.address(), "https://two.test/");
        window.open_arrives("t1");
        assert_eq!(window.loads(), 1);
        assert!(!window.shows_home() && window.page_has_keys());
    }

    #[gpui::test]
    fn a_tab_that_comes_out_of_sight_goes_to_its_address_later(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE]);
        window.cx.simulate_keystrokes("ctrl-t");
        window.enter("two.test");
        window.cx.simulate_keystrokes("enter");
        window.come_back(|window| window.open_arrives("t1"), Target::OwnTabs);
        assert_eq!(window.loads(), 1);
        assert!(!window.shows_home() && window.page_has_keys());
    }

    #[gpui::test]
    fn a_new_tab_that_comes_leaves_the_next_address_the_keys(cx: &mut TestAppContext) {
        let mut window = open(cx, &[]);
        window.enter("one.test");
        window.cx.simulate_keystrokes("enter ctrl-l");
        window.cx.simulate_input("two");
        window.open_arrives("t0");
        assert_eq!(window.loads(), 1);
        window.change(|frame| arrive(frame, "t0", ONE));
        assert!(!window.page_has_keys());
        window.cx.simulate_input(" more");
        assert_eq!(window.address(), "two more");
    }

    #[gpui::test]
    fn a_new_tab_opens_beside_one_that_came_out_of_sight(cx: &mut TestAppContext) {
        let mut window = open(cx, &[]);
        window.enter("one.test");
        window.cx.simulate_keystrokes("enter");
        window.asked.commands();
        window.come_back(|window| window.open_arrives("t0"), Target::NewTab(None));
        let load = TabCommand::Load(Tab("t0".into()), Load::Address(ONE.into()));
        assert_eq!(window.asked.commands(), [load, TabCommand::Open(None)]);
        window.open_arrives("t1");
        assert!(window.shows_home());
    }

    #[gpui::test]
    fn an_address_does_not_outlast_the_service_its_tab_was_in(cx: &mut TestAppContext) {
        let mut window = open(cx, &[]);
        window.enter("one.test");
        window.cx.simulate_keystrokes("enter");
        let stops = |window: &mut Opened| {
            window.open_arrives("t0");
            let own = window.view.read_with(window.cx, |view, _| view.own.clone());
            own.update(window.cx, |own, cx| own.stop(cx));
        };
        window.come_back(stops, Target::OwnTabs);
        assert_eq!(window.address(), "");
        let own = window.view.read_with(window.cx, |view, _| view.own.clone());
        assert_eq!(
            own.read_with(window.cx, |own, _| own.first_address.clone()),
            None
        );
    }

    /// The first of `urls` was on show.
    fn saved(urls: &[&str]) -> SavedTabs {
        let tab = |url: &&str| SavedTab {
            id: format!("saved-1-{url}"),
            url: (*url).into(),
            title: String::new(),
        };
        SavedTabs {
            tabs: urls.iter().map(tab).collect(),
            shown: 0,
        }
    }

    /// `urls` were open when the service stopped, the first one on show.
    fn stopped<'a>(cx: &'a mut TestAppContext, urls: &[&str]) -> (Opened<'a>, Entity<OwnTabs>) {
        let window = open(cx, urls);
        saved(urls).write(window.state.path()).unwrap();
        let own = window.view.read_with(window.cx, |view, _| view.own.clone());
        own.update(window.cx, |own, cx| own.stop(cx));
        window.cx.run_until_parked();
        (window, own)
    }

    #[gpui::test]
    fn an_app_that_starts_lists_the_tabs_of_the_last_one(cx: &mut TestAppContext) {
        let state = tempfile::tempdir().unwrap();
        saved(&[ONE, TWO]).write(state.path()).unwrap();
        let (view, _state, cx) = start_in(state, None, cx);
        view.read_with(cx, |view, cx| {
            let own = view.own.read(cx);
            assert_eq!(own.rows().len(), 2);
            assert!(own.rows().iter().all(|row| own.sleeps(&row.tab)));
            assert!(view.shows_home(cx) && !own.is_started());
        });
    }

    fn reopen(own: &Entity<OwnTabs>, window: &mut Opened, tabs: &[(&str, &str)], shown: &str) {
        for step in 0..4 {
            own.update(window.cx, |own, cx| own.reopens(step, tabs, shown, cx));
            window.cx.run_until_parked();
        }
    }

    fn row_urls(own: &Entity<OwnTabs>, window: &mut Opened) -> Vec<String> {
        own.read_with(window.cx, |own, _| {
            own.rows().iter().map(|row| row.url.clone()).collect()
        })
    }

    #[gpui::test]
    fn tabs_from_the_last_time_open_once_one_is_chosen(cx: &mut TestAppContext) {
        let (mut window, own) = stopped(cx, &[ONE, TWO]);
        assert_eq!(row_urls(&own, &mut window), [ONE, TWO]);
        assert!(window.shows_home() && !window.has_page());
        let started = |window: &mut Opened| own.read_with(window.cx, |own, _| own.is_started());
        assert!(!started(&mut window), "nothing starts by itself");
        // The row under the pointer is that of the second tab.
        let row = window.cx.debug_bounds("tab-label").unwrap().center();
        window.cx.simulate_click(row, Modifiers::none());
        window.cx.run_until_parked();
        assert!(started(&mut window));
        assert!(window.shows_home(), "until they are open");

        let tabs = [("t0", ONE), ("t1", TWO)];
        reopen(&own, &mut window, &tabs, "t1");
        assert!(!window.shows_home() && window.page_has_keys());
        assert_eq!((window.address(), window.loads()), (TWO.into(), 1));
        let sleeps = |window: &mut Opened, id: &str| {
            own.read_with(window.cx, |own, _| own.sleeps(&Tab(id.into())))
        };
        assert!(sleeps(&mut window, "t0") && !sleeps(&mut window, "t1"));

        // A reload before there is a page goes to its address.
        let mut sent = window.page_commands();
        let state = |window: &mut Opened| {
            (window.view).read_with(window.cx, |view, cx| view.load_state(cx))
        };
        assert_eq!(state(&mut window), Some("Loading"));
        window.change(|frame| frame.tabs.tab_mut("t1").unwrap().loading = true);
        window.cx.simulate_keystrokes("escape");
        window.change(|frame| frame.tabs.tab_mut("t1").unwrap().loading = false);
        assert_eq!(sent_to(&mut sent), [DriveInput::Stop]);
        assert_eq!(state(&mut window), None, "nothing is loaded");
        window.cx.simulate_keystrokes("f5");
        assert_eq!(sent_to(&mut sent), [navigate(TWO)]);

        let select = |window: &mut Opened, id: &str| {
            window.change(|frame| assert!(frame.tabs.select(&Tab(id.into()))));
        };
        select(&mut window, "t0");
        assert_eq!((window.address(), window.loads()), (ONE.into(), 1));
        assert!(!sleeps(&mut window, "t0"));
    }

    #[gpui::test]
    fn the_tab_chosen_last_shows_first_and_no_other_loads(cx: &mut TestAppContext) {
        let (mut window, own) = stopped(cx, &[ONE, TWO]);
        let rows: Vec<_> = own.read_with(window.cx, |own, _| {
            own.rows().iter().map(|row| row.tab.clone()).collect()
        });
        for row in &rows {
            window.go_to(Target::OwnTab(row.clone()));
        }
        // The worker had shown the first one already.
        let tabs = [("t0", ONE), ("t1", TWO)];
        reopen(&own, &mut window, &tabs, "t0");
        assert!(!window.has_page(), "the second one comes");
        window.change(|frame| assert!(frame.tabs.select(&Tab("t1".into()))));
        assert_eq!((window.address(), window.loads()), (TWO.into(), 1));
        assert!(own.read_with(window.cx, |own, _| own.sleeps(&Tab("t0".into()))));
    }

    #[gpui::test]
    fn settings_keep_what_is_typed_while_the_tabs_open(cx: &mut TestAppContext) {
        let (mut window, own) = stopped(cx, &[ONE, TWO]);
        window.cx.simulate_keystrokes("ctrl-tab ctrl-l");
        window.cx.simulate_input("three");
        window.cx.simulate_keystrokes("ctrl-,");
        assert_eq!(window.screen(), "settings");
        reopen(&own, &mut window, &[("t0", ONE), ("t1", TWO)], "t0");
        window.cx.simulate_keystrokes("ctrl-,");
        assert_eq!((window.screen(), window.loads()), ("", 1));
        assert_eq!(window.address(), "three");
    }

    #[gpui::test]
    fn what_is_typed_while_the_tabs_open_stays(cx: &mut TestAppContext) {
        let (mut window, own) = stopped(cx, &[ONE, TWO]);
        window.cx.simulate_keystrokes("ctrl-tab ctrl-l");
        window.cx.simulate_input("thr");
        let tabs = [("t0", ONE), ("t1", TWO)];
        reopen(&own, &mut window, &tabs, "t0");
        assert_eq!(window.loads(), 1, "its page loads behind it");
        window.cx.simulate_input("ee.test");
        assert_eq!(window.address(), "three.test");
        // A reload before that is there goes to it, and not to the last page.
        let mut sent = window.page_commands();
        window.cx.simulate_keystrokes("enter f5");
        let three = navigate("https://three.test/");
        assert_eq!(sent_to(&mut sent), [three.clone(), three]);
    }

    #[gpui::test]
    fn ctrl_tab_goes_to_the_tab_shown_last_time(cx: &mut TestAppContext) {
        let (window, own) = stopped(cx, &[ONE, TWO]);
        window.cx.simulate_keystrokes("ctrl-tab");
        assert!(own.read_with(window.cx, |own, _| own.is_started()));
        let wanted = (window.view).read_with(window.cx, |view, _| view.wanted.clone());
        let last = own.read_with(window.cx, |own, _| own.saved_on_show().cloned());
        assert!(wanted.is_some() && wanted == last);
    }

    #[gpui::test]
    fn a_new_tab_opens_beside_those_from_the_last_time(cx: &mut TestAppContext) {
        let (mut window, own) = stopped(cx, &[ONE, TWO]);
        window.cx.simulate_keystrokes("ctrl-t");
        assert!(own.read_with(window.cx, |own, _| own.is_started() && own.is_opening()));
        let tabs = [("t0", ONE), ("t1", TWO)];
        reopen(&own, &mut window, &tabs, "t1");
        assert!(window.shows_home() && !window.has_page(), "for the new one");
        window.open_arrives("t2");
        assert!(window.shows_home());
        assert!(own.read_with(window.cx, |own, _| own.sleeps(&Tab("t1".into()))));
    }

    #[gpui::test]
    fn a_list_that_cannot_be_saved_is_said_until_it_is_dismissed(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE]);
        let own = window.view.read_with(window.cx, |view, _| view.own.clone());
        own.update(window.cx, |own, cx| own.cannot_save(cx));
        window.answer(TabCommand::Stop(Tab("t0".into())), Some("Not now."));
        for left in [Some("No room."), None] {
            own.update(window.cx, |own, cx| own.clear_error(cx));
            window.answer(TabCommand::Stop(Tab("t0".into())), None);
            let error = own.read_with(window.cx, |own, _| own.error().map(str::to_owned));
            assert_eq!(error.as_deref(), left);
        }
    }

    #[gpui::test]
    fn a_tab_from_the_last_time_closes_without_a_start(cx: &mut TestAppContext) {
        let (mut window, own) = stopped(cx, &[ONE, TWO]);
        let first = own.read_with(window.cx, |own, _| own.saved_on_show().cloned());
        (window.view).update_in(window.cx, |view, window, cx| {
            view.close_tab(&first.unwrap(), window, cx);
        });
        assert_eq!(row_urls(&own, &mut window), [TWO]);
        assert!(!own.read_with(window.cx, |own, _| own.is_started()));
    }

    #[gpui::test]
    fn a_new_tab_opens_after_one_that_failed_out_of_sight(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE]);
        window.enter("ch:two.test");
        window.cx.simulate_keystrokes("enter");
        window.asked.commands();
        let fails = |window: &mut Opened| window.answer(TabCommand::Open(None), Some("No room."));
        window.come_back(fails, Target::NewTab(None));
        assert_eq!(window.asked.commands(), [TabCommand::Open(None)]);
        window.open_arrives("t1");
        assert!(window.shows_home(), "the old address was for the other tab");

        window.cx.simulate_keystrokes("ctrl-t");
        window.come_back(fails, Target::OwnTabs);
        assert!(window.cx.debug_bounds("notice").is_some());
    }

    #[gpui::test]
    fn choosing_the_shown_blank_tab_leaves_the_address_the_keys(cx: &mut TestAppContext) {
        let mut window = open(cx, &["about:blank"]);
        window.cx.simulate_keystrokes("ctrl-tab");
        window.cx.simulate_input("one");
        assert_eq!(window.address(), "one");
    }

    #[gpui::test]
    fn a_tab_on_its_way_out_is_not_taken_again(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE, TWO]);
        window.cx.simulate_keystrokes("ctrl-l escape ctrl-w");
        window.cx.run_until_parked();
        assert!(!window.has_page());
        window.change(|frame| frame.tabs.tab_mut("t0").unwrap().loading = true);
        assert!(!window.has_page());
        // The shortcuts still work meanwhile, and one close is enough.
        window.cx.simulate_keystrokes("ctrl-w ctrl-tab");
        let t0 = || Tab("t0".into());
        assert_eq!(
            window.asked.commands(),
            [
                TabCommand::Close(t0()),
                TabCommand::Select(Tab("t1".into()))
            ]
        );
        window.answer(TabCommand::Close(t0()), Some("Someone else has it."));
        assert!(window.has_page(), "it stays open");
        window.cx.simulate_keystrokes("ctrl-w");
        window.change(|frame| frame.apply(&Event::TabClosed { tab: "t0".into() }));
        assert_eq!(window.address(), TWO);
        assert!(window.has_page());
    }

    #[gpui::test]
    fn an_address_without_a_page_leaves_the_start_page_in_place(cx: &mut TestAppContext) {
        let mut window = open(cx, &[]);
        window.cx.simulate_keystrokes("ctrl-t");
        window.open_arrives("t0");
        window.enter("about:blank");
        window.cx.simulate_keystrokes("enter");
        assert!(window.shows_home() && !window.page_has_keys());
        window.enter("one.test/file.zip");
        window.cx.simulate_keystrokes("enter");
        assert!(!window.shows_home());
        for loading in [true, false] {
            assert!(!window.shows_home());
            window.change(|frame| frame.tabs.tab_mut("t0").unwrap().loading = loading);
        }
        assert!(window.shows_home(), "a download");
    }

    #[gpui::test]
    fn the_window_is_titled_after_the_page(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE]);
        assert_eq!(window.cx.window_title().as_deref(), Some("Clast Browser"));
        window.change(|frame| frame.tabs.tab_mut("t0").unwrap().title = "Atlas\u{202e}".into());
        let title = window.cx.window_title();
        assert_eq!(title.as_deref(), Some("Atlas — Clast Browser"));
    }

    #[gpui::test]
    fn the_shortcuts_open_close_and_switch_tabs(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE, TWO, "https://three.test/"]);
        let tab = |id: &str| Tab(id.into());
        for (keys, asks) in [
            ("ctrl-tab", TabCommand::Select(tab("t1"))),
            ("ctrl-shift-tab", TabCommand::Select(tab("t2"))),
            ("ctrl-w", TabCommand::Close(tab("t0"))),
            ("ctrl-t", TabCommand::Open(None)),
        ] {
            // The keyboard repeats a held key.
            window.cx.simulate_event(KeyDownEvent {
                keystroke: gpui::Keystroke::parse(keys).unwrap(),
                is_held: true,
                prefer_character_input: false,
            });
            assert_eq!(window.asked.commands(), [], "{keys}");
            window.cx.simulate_keystrokes(keys);
            assert_eq!(window.asked.commands(), vec![asks.clone()], "{keys}");
            // It did not work.
            window.answer(asks, Some("No."));
        }
    }

    #[gpui::test]
    fn quick_switches_count_from_where_the_last_one_leads(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE, TWO, "https://three.test/"]);
        let select = |id: &str| TabCommand::Select(Tab(id.into()));
        let mut switch = |keys: &str, asks: &[&str]| {
            window.cx.simulate_keystrokes(keys);
            let asks: Vec<_> = asks.iter().map(|id| select(id)).collect();
            assert_eq!(window.asked.commands(), asks, "{keys}");
            asks
        };
        let mut asked = switch("ctrl-tab ctrl-tab", &["t1", "t2"]);
        asked.extend(switch("ctrl-shift-tab", &["t1"]));
        // The first one is there, and more are to come.
        window.change(|frame| assert!(frame.tabs.select(&Tab("t1".into()))));
        window.answer(asked.remove(0), None);
        window.cx.simulate_keystrokes("ctrl-tab");
        assert_eq!(window.asked.commands(), [select("t2")]);
        asked.push(select("t2"));
        // A click on the tab on show counts too.
        let row = window.cx.debug_bounds("tab-t1").unwrap().center();
        window.cx.simulate_click(row, Modifiers::none());
        assert_eq!(window.asked.commands(), [select("t1")]);
        asked.push(select("t1"));
        for command in asked {
            let TabCommand::Select(tab) = &command else {
                unreachable!()
            };
            window.change(|frame| assert!(frame.tabs.select(tab)));
            window.answer(command, None);
        }
        window.cx.simulate_click(row, Modifiers::none());
        assert_eq!(window.asked.commands(), [], "it is on show");
        window.cx.simulate_keystrokes("ctrl-tab");
        assert_eq!(window.asked.commands(), [select("t2")]);
        // One of those to come closed since.
        window.cx.simulate_keystrokes("ctrl-tab");
        assert_eq!(window.asked.commands(), [select("t0")]);
        window.change(|frame| frame.apply(&Event::TabClosed { tab: "t0".into() }));
        window.cx.simulate_keystrokes("ctrl-tab");
        assert_eq!(window.asked.commands(), [select("t1")]);
    }

    #[gpui::test]
    fn the_worker_hears_where_the_person_sends_a_tab(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE]);
        window.enter(TWO);
        window.cx.simulate_keystrokes("enter");
        let goes = window.asked.goes();
        assert_eq!(goes, [("t0".to_owned(), Some(TWO.to_owned()))]);
        window.change(|frame| frame.tabs.tab_mut("t0").unwrap().loading = true);
        let stop = window.cx.debug_bounds("toolbar-Stop").unwrap().center();
        window.cx.simulate_click(stop, Modifiers::none());
        assert_eq!(window.asked.goes(), [("t0".to_owned(), None)]);
        window.cx.simulate_keystrokes("ctrl-w");
        window.enter(TWO);
        window.cx.simulate_keystrokes("enter");
        assert_eq!(window.asked.goes(), [], "a tab that closes");
    }

    #[gpui::test]
    fn stop_shows_and_ends_a_load_from_the_moment_of_enter(cx: &mut TestAppContext) {
        // A new tab, and one with a page.
        for from in ["about:blank", ONE] {
            let mut window = open(cx, &[from]);
            window.enter("two.test/a");
            window.cx.simulate_keystrokes("enter");
            let mut sent = window.page_commands();
            let state = |window: &mut Opened| {
                (window.view).read_with(window.cx, |view, cx| view.load_state(cx))
            };
            assert_eq!(state(&mut window), Some("Loading"));
            assert!(window.cx.debug_bounds("toolbar-Reload").is_none());
            window.click("toolbar-Stop");
            assert_eq!(sent_to(&mut sent), [DriveInput::Stop]);
            // The browser says that it went, and that it stopped.
            for loading in [true, false] {
                window.change(|frame| frame.tabs.tab_mut("t0").unwrap().loading = loading);
            }
            assert_ne!(state(&mut window), Some("Loading"));
        }
        // The browser refuses it, and no load starts.
        let mut window = open(cx, &["about:blank"]);
        window.enter("two.test/a");
        window.cx.simulate_keystrokes("enter");
        window.view.update(window.cx, |view, cx| {
            let page = view.page.clone().unwrap();
            page.update(cx, |page, _| {
                page.loads.asked = None;
                page.loads.failed(&(page.loads.count, "Refused.".into()));
            });
            assert_eq!(view.load_state(cx), Some("Failed"));
            page.update(cx, |page, cx| {
                page.close_notice(crate::watch_window::Notice::Load, cx)
            });
        });
        window.cx.run_until_parked();
        assert!(window.shows_home(), "it stayed blank");
    }

    #[gpui::test]
    fn a_double_click_on_reload_does_not_stop_the_load(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE]);
        let mut sent = window.page_commands();
        let at = window.cx.debug_bounds("toolbar-Reload").unwrap().center();
        for click_count in [1, 2] {
            let (button, modifiers) = (gpui::MouseButton::Left, Modifiers::none());
            window.cx.simulate_event(gpui::MouseDownEvent {
                position: at,
                button,
                modifiers,
                click_count,
                first_mouse: false,
            });
            window.cx.simulate_event(gpui::MouseUpEvent {
                position: at,
                button,
                modifiers,
                click_count,
            });
        }
        assert_eq!(sent_to(&mut sent), [DriveInput::Reload]);
        window.click("toolbar-Stop");
        assert_eq!(sent_to(&mut sent), [DriveInput::Stop]);
    }

    #[gpui::test]
    fn an_address_and_the_buttons_send_the_shown_page(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE]);
        let mut sent = window.page_commands();
        window.enter("two.test/a");
        window.cx.simulate_keystrokes("enter");
        assert_eq!(sent_to(&mut sent), [navigate("https://two.test/a")]);
        assert!(window.page_has_keys());
        assert_eq!(window.address(), "two.test/a");
        window.change(|frame| {
            let row = frame.tabs.tab_mut("t0").unwrap();
            (row.can_go_back, row.loading) = (true, true);
        });
        let mut click = |at: &'static str| {
            let at = window.cx.debug_bounds(at).unwrap().center();
            window.cx.simulate_click(at, Modifiers::none());
            sent_to(&mut sent)
        };
        assert_eq!(click("toolbar-Back"), [DriveInput::Back]);
        assert_eq!(click("toolbar-Forward"), [], "nowhere to go");
        assert_eq!(click("toolbar-Stop"), [DriveInput::Stop]);
        window.cx.simulate_keystrokes("f5");
        assert_eq!(sent_to(&mut sent), [DriveInput::Reload]);
    }

    #[gpui::test]
    fn a_saved_keyword_searches_with_its_engine(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE]);
        let engine = Fields {
            name: "Orchard".into(),
            keyword: "or".into(),
            url: "https://orchard.test/?q=%s".into(),
            suggest: String::new(),
        };
        search_engines::save(window.state.path(), None, &engine).unwrap();
        let mut sent = window.page_commands();
        window.enter("or red apples");
        window.cx.simulate_keystrokes("enter");
        let search = navigate("https://orchard.test/?q=red%20apples");
        assert_eq!(sent_to(&mut sent), [search]);
        assert!(super::super::settings::offers(
            settings_search::find("Search engines")[0].entry
        ));
    }

    #[gpui::test]
    fn keys_and_the_pointer_pick_a_suggestion(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE, "https://two.test/a", "https://two.test/b"]);
        let list = |window: &mut Opened| window.cx.debug_bounds("suggestions").is_some();
        window.enter("two.test");
        assert!(list(&mut window));
        window.cx.simulate_keystrokes("down down enter");
        assert_eq!(
            window.asked.commands(),
            [TabCommand::Select(Tab("t2".into()))]
        );
        assert!(!list(&mut window));
        assert_eq!(window.address(), ONE, "the tab's own address is back");

        window.enter("two.test");
        let first = window.cx.debug_bounds("suggestion-0").unwrap();
        let at = first.origin + point(gpui::px(60.), gpui::px(8.));
        window.cx.simulate_click(at, Modifiers::none());
        assert_eq!(
            window.asked.commands(),
            [TabCommand::Select(Tab("t1".into()))]
        );
        assert!(!list(&mut window));
    }

    #[gpui::test]
    fn escape_closes_the_list_and_then_gives_the_page_the_keys(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE, TWO]);
        window.enter("two");
        window.cx.simulate_keystrokes("escape");
        assert!(window.cx.debug_bounds("suggestions").is_none());
        assert_eq!(window.address(), "two");
        window.cx.simulate_keystrokes("escape");
        assert_eq!(window.address(), ONE);
        assert!(window.page_has_keys());
    }

    #[gpui::test]
    fn a_tab_a_page_opened_gets_the_keys_once_it_has_a_page(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE]);
        window.change(|frame| {
            arrive(frame, "t1", "about:blank");
            frame.tabs.select(&Tab("t1".into()));
        });
        for loading in [true, false] {
            window.change(|frame| frame.tabs.tab_mut("t1").unwrap().loading = loading);
            assert!(!window.shows_home(), "the page may have written into it");
            assert!(window.has_page() && window.page_has_keys());
        }
        window.change(|frame| arrive(frame, "t1", TWO));
        assert!(window.page_has_keys());
        assert_eq!(window.address(), TWO);
    }

    #[gpui::test]
    fn the_shown_tab_is_in_view_in_a_long_list(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE; 40]);
        let mut in_view = |keys, row| {
            window.cx.simulate_keystrokes(keys);
            for command in window.asked.commands() {
                let TabCommand::Select(tab) = command else {
                    panic!("{command:?}");
                };
                window.change(|frame| assert!(frame.tabs.select(&tab)));
            }
            let bounds = window.cx.debug_bounds(row).unwrap();
            assert!(
                bounds.top() > gpui::px(0.) && bounds.bottom() < gpui::px(650.),
                "{row}"
            );
        };
        in_view("ctrl-shift-tab", "tab-t39");
        in_view("ctrl-tab", "tab-t0");
    }

    #[gpui::test]
    fn a_question_about_a_file_marks_its_tab_and_gives_the_keys_back(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE, TWO]);
        let files = window
            .view
            .read_with(window.cx, |view, _| view.files.clone());
        let (answers, mut answered) = mpsc::unbounded_channel();
        let (url, filename) = (
            "https://one.test/a.pdf".into(),
            format!("{}.pdf", "W".repeat(90)),
        );
        files.update(window.cx, |files, cx| {
            files.answer_to(answers);
            let news = News::Asked {
                request: 7,
                tab: Tab("t0".into()),
                origin: format!("https://{}.test", "w".repeat(60)),
                want: AppWant::Download { url, filename },
                by_person: true,
            };
            files.hear(news, cx);
        });
        let page = window.cx.debug_bounds("page-area").unwrap();
        for percent in crate::INTERFACE_SIZES {
            window
                .cx
                .update(|_, cx| theme::set_interface_size(percent, cx));
            for (width, height) in [(420., 260.), (960., 650.)] {
                let size = gpui::size(gpui::px(width), gpui::px(height));
                window.cx.simulate_resize(size);
                window.cx.run_until_parked();
                let area = window.cx.debug_bounds("page-area").unwrap();
                let card = window.cx.debug_bounds("file-card").unwrap();
                for part in ["file-save", "F6 to answer"] {
                    let part = window.cx.debug_bounds(part).unwrap();
                    assert!(card.contains(&part.origin), "{percent}: {part:?}");
                    assert!(card.contains(&part.bottom_right()), "{percent}: {part:?}");
                }
                let says = window.cx.debug_bounds("file-text").unwrap();
                assert!(
                    says.size.height >= theme::ui(theme::TEXT_SM),
                    "{percent}: {says:?}"
                );
                assert!(area.contains(&card.origin), "{percent}: {card:?}");
                assert!(area.contains(&card.bottom_right()), "{percent}: {card:?}");
            }
        }
        window.cx.update(|_, cx| theme::set_interface_size(100, cx));
        window.cx.run_until_parked();
        assert_eq!(window.cx.debug_bounds("page-area"), Some(page));
        assert!(files.read_with(window.cx, |files, _| files.asks(&Tab("t0".into()))));

        window.cx.simulate_keystrokes("ctrl-l");
        assert!(!window.page_has_keys());
        let no = window.cx.debug_bounds("file-no").unwrap().center();
        window.cx.simulate_click(no, Modifiers::none());
        assert!(answered.try_recv().is_err(), "it was not for this question");
        window
            .cx
            .executor()
            .advance_clock(std::time::Duration::from_secs(1));
        window.cx.simulate_event(gpui::MouseDownEvent {
            button: MouseButton::Left,
            position: no,
            click_count: 2,
            ..Default::default()
        });
        window.cx.simulate_event(gpui::MouseUpEvent {
            button: MouseButton::Left,
            position: no,
            click_count: 2,
            ..Default::default()
        });
        assert!(answered.try_recv().is_err(), "the second of a double-click");
        window.cx.simulate_click(no, Modifiers::none());
        window.cx.run_until_parked();
        assert_eq!(answered.try_recv(), Ok((7, AppAnswer::Refuse)));
        assert!(window.cx.debug_bounds("file-card").is_none());
        assert!(window.page_has_keys());
    }

    fn asks_to_save(request: u64, tab: &str) -> News {
        let (url, filename) = ("https://one.test/a.pdf".into(), "a.pdf".into());
        News::Asked {
            request,
            tab: Tab(tab.into()),
            origin: "https://one.test".into(),
            want: AppWant::Download { url, filename },
            by_person: true,
        }
    }

    impl Opened<'_> {
        /// `files` hears `news`, and a second passes: the card takes answers.
        fn hear(&mut self, files: &Entity<Files>, news: News) {
            files.update(self.cx, |files, cx| files.hear(news, cx));
            self.cx.run_until_parked();
            self.cx.executor().advance_clock(Duration::from_secs(1));
        }

        fn card_has_keys(&mut self, files: &Entity<Files>) -> bool {
            files.update_in(self.cx, |files, window, _| files.has_keys(window))
        }

        fn address_has_keys(&mut self) -> bool {
            self.view.update_in(self.cx, |view, window, cx| {
                view.address.read(cx).has_focus(window, cx)
            })
        }
    }

    /// The keys the page was sent.
    fn keys(sent: &mut mpsc::UnboundedReceiver<Command>) -> Vec<String> {
        std::iter::from_fn(|| sent.try_recv().ok())
            .filter_map(|command| match command {
                Command::Input(DriveInput::Key { key }) => Some(key),
                _ => None,
            })
            .collect()
    }

    #[gpui::test]
    fn keys_alone_answer_a_question_of_an_own_tab(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE]);
        window.activate();
        own_page(&mut window);
        let mut sent = window.page_commands();
        let files = window
            .view
            .read_with(window.cx, |view, _| view.files.clone());
        let (answers, mut answered) = mpsc::unbounded_channel();
        files.update(window.cx, |files, _| files.answer_to(answers));
        (window.view).update_in(window.cx, |view, window, cx| view.focus_page(window, cx));

        press_keys(window.cx, "f6");
        assert!(window.page_has_keys(), "there is no card");
        window.hear(&files, asks_to_save(1, "t0"));
        press_keys(window.cx, "tab enter");
        assert_eq!(keys(&mut sent), ["Tab", "Enter"], "they are the page's");

        assert!(window.cx.debug_bounds("F6 to answer").is_some());
        press_keys(window.cx, "f6");
        assert!(window.card_has_keys(&files));
        assert!(window.cx.debug_bounds("F6 to go back").is_some());
        press_keys(window.cx, "f6");
        assert!(window.page_has_keys(), "it goes back, too");

        // Tab leaves the card for the window's buttons.
        press_keys(window.cx, "f6 tab tab tab");
        assert!(!window.card_has_keys(&files) && !window.page_has_keys());
        press_keys(window.cx, "f6");
        assert!(window.card_has_keys(&files));
        press_keys(window.cx, "f6");
        assert!(window.page_has_keys(), "not a button again");

        // From Don't Save over Save As… to Save.
        press_keys(window.cx, "f6 tab tab enter");
        let (request, answer) = answered.try_recv().unwrap();
        assert!(matches!((request, answer), (1, AppAnswer::Save { .. })));
        assert!(window.page_has_keys());

        window.hear(&files, asks_to_save(2, "t0"));
        press_keys(window.cx, "f6 tab shift-tab enter");
        assert_eq!(answered.try_recv(), Ok((2, AppAnswer::Refuse)));
        assert!(window.page_has_keys());

        // One that ends by itself does not take the keys along.
        window.hear(&files, asks_to_save(3, "t0"));
        press_keys(window.cx, "f6");
        assert!(window.card_has_keys(&files));
        let end = AppRequestEnd::Cancelled;
        window.hear(&files, News::Ended { request: 3, end });
        assert!(window.page_has_keys());

        assert_eq!(keys(&mut sent), Vec::<String>::new());
        press_keys(window.cx, "enter");
        assert_eq!(keys(&mut sent), ["Enter"]);
    }

    #[gpui::test]
    fn a_question_the_person_is_at_stays_until_it_is_over(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE, TWO]);
        window.activate();
        own_page(&mut window);
        let files = window
            .view
            .read_with(window.cx, |view, _| view.files.clone());
        let (answers, mut answered) = mpsc::unbounded_channel();
        files.update(window.cx, |files, _| files.answer_to(answers));
        window.hear(&files, asks_to_save(1, "t1"));
        press_keys(window.cx, "f6");
        assert!(window.card_has_keys(&files));
        // It would go first, being of the tab on show.
        window.hear(&files, asks_to_save(2, "t0"));
        press_keys(window.cx, "enter");
        assert_eq!(answered.try_recv(), Ok((1, AppAnswer::Refuse)));
        assert!(window.page_has_keys());
        let line = files.read_with(window.cx, |files, _| files.line());
        assert_eq!(line, "Save “a.pdf” from one.test?");

        press_keys(window.cx, "f6");
        window.hear(&files, asks_to_save(3, "t1"));
        let end = AppRequestEnd::Cancelled;
        window.hear(&files, News::Ended { request: 2, end });
        press_keys(window.cx, "enter");
        assert!(answered.try_recv().is_err(), "it was not for this one");

        // What only tells of a file hides no question.
        press_keys(window.cx, "f6 tab tab enter f6");
        assert!(window.card_has_keys(&files));
        window.hear(&files, asks_to_save(4, "t0"));
        let line = files.read_with(window.cx, |files, _| files.line());
        assert_eq!(line, "Save “a.pdf” from one.test?");
        assert!(window.page_has_keys());
    }

    #[gpui::test]
    fn a_key_answers_a_question_that_has_just_come(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE]);
        window.activate();
        own_page(&mut window);
        let files = window
            .view
            .read_with(window.cx, |view, _| view.files.clone());
        let (answers, mut answered) = mpsc::unbounded_channel();
        files.update(window.cx, |files, cx| {
            files.answer_to(answers);
            files.hear(asks_to_save(1, "t0"), cx);
        });
        window.cx.run_until_parked();
        press_keys(window.cx, "f6 enter");
        assert_eq!(answered.try_recv(), Ok((1, AppAnswer::Refuse)));
    }

    #[gpui::test]
    fn a_tab_that_opens_late_leaves_the_keys_to_a_card(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE]);
        window.activate();
        let files = window
            .view
            .read_with(window.cx, |view, _| view.files.clone());
        window.hear(&files, asks_to_save(1, "t0"));
        press_keys(window.cx, "ctrl-t");
        window.enter(TWO);
        press_keys(window.cx, "enter f6");
        assert!(window.card_has_keys(&files));
        window.change(|frame| arrive(frame, "t1", "about:blank"));
        window.answer(TabCommand::Open(None), None);
        assert!(window.has_page(), "it is on its way");
        assert!(window.card_has_keys(&files));
    }

    #[gpui::test]
    fn the_address_has_the_keys_again_after_a_card(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE]);
        window.activate();
        let files = window
            .view
            .read_with(window.cx, |view, _| view.files.clone());
        let (answers, mut answered) = mpsc::unbounded_channel();
        files.update(window.cx, |files, _| files.answer_to(answers));
        window.enter("two");

        window.hear(&files, asks_to_save(1, "t0"));
        press_keys(window.cx, "f6 enter");
        assert_eq!(answered.try_recv(), Ok((1, AppAnswer::Refuse)));
        assert!(window.address_has_keys(), "after an answer");

        window.hear(&files, asks_to_save(2, "t0"));
        press_keys(window.cx, "f6");
        assert!(window.card_has_keys(&files));
        let end = AppRequestEnd::Timeout;
        window.hear(&files, News::Ended { request: 2, end });
        assert!(
            window.address_has_keys(),
            "after a question nobody answered"
        );
        window.cx.simulate_input("s");
        assert_eq!(window.address(), "twos", "it takes text at once");

        window.hear(&files, asks_to_save(3, "t0"));
        press_keys(window.cx, "f6 tab enter");
        assert!(!window.address_has_keys(), "the system's dialog is up");
        window.cx.simulate_new_path_selection(|_| None);
        window.cx.run_until_parked();
        assert!(window.address_has_keys(), "after it");
        assert_eq!(window.address(), "twos");
        assert!(answered.try_recv().is_err());
    }

    fn asks_for_a_file(request: u64, tab: &str) -> News {
        News::Asked {
            request,
            tab: Tab(tab.into()),
            origin: "https://one.test".into(),
            want: AppWant::Files { multiple: false },
            by_person: false,
        }
    }

    #[gpui::test]
    fn what_is_typed_for_a_dialog_reaches_nothing_in_the_window(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE]);
        window.activate();
        own_page(&mut window);
        let mut sent = window.page_commands();
        let files = window
            .view
            .read_with(window.cx, |view, _| view.files.clone());
        let (answers, mut answered) = mpsc::unbounded_channel();
        files.update(window.cx, |files, _| files.answer_to(answers));
        let typed = "a space tab shift-tab backspace escape enter";
        (window.view).update_in(window.cx, |view, window, cx| view.focus_page(window, cx));

        // By a key and by the pointer, from the page.
        window.hear(&files, asks_to_save(1, "t0"));
        for by_key in [true, false] {
            match by_key {
                true => press_keys(window.cx, "f6 tab enter"),
                false => window.click("file-save-as"),
            }
            press_keys(window.cx, typed);
            window.cx.simulate_new_path_selection(|_| None);
            window.cx.run_until_parked();
            assert_eq!(keys(&mut sent), Vec::<String>::new(), "{by_key}");
            assert!(window.page_has_keys(), "{by_key}");
        }
        press_keys(window.cx, "enter");
        assert_eq!(keys(&mut sent), ["Enter"]);

        // From the address, also with a question that ends meanwhile.
        window.enter("two");
        window.click("file-save-as");
        press_keys(window.cx, typed);
        window.cx.simulate_input("x");
        let end = AppRequestEnd::Cancelled;
        window.hear(&files, News::Ended { request: 1, end });
        assert!(window.cx.debug_bounds("file-card").is_none());
        if !cfg!(windows) {
            press_keys(window.cx, typed);
            assert!(!window.address_has_keys(), "the dialog is still up");
        }
        window.cx.simulate_new_path_selection(|_| None);
        window.cx.run_until_parked();
        assert!(window.address_has_keys());
        assert_eq!(window.address(), "two");
        window.cx.simulate_input("s");
        assert_eq!(window.address(), "twos");

        // A no to the question does not close the dialog everywhere.
        window.hear(&files, asks_to_save(2, "t0"));
        window.click("file-save-as");
        window.click("file-no");
        assert_eq!(answered.try_recv(), Ok((2, AppAnswer::Refuse)));
        if !cfg!(windows) {
            assert!(!window.address_has_keys() && !window.page_has_keys());
        }
        window.cx.simulate_new_path_selection(|_| None);
        window.cx.run_until_parked();
        assert!(window.address_has_keys());

        // The place chosen there counts, and the keys go back as well.
        window.hear(&files, asks_to_save(3, "t0"));
        press_keys(window.cx, "f6 tab enter");
        let place = window.state.path().join("b.pdf");
        window.cx.simulate_new_path_selection(|_| Some(place));
        window.cx.run_until_parked();
        let (request, answer) = answered.try_recv().unwrap();
        assert!(matches!((request, answer), (3, AppAnswer::Save { .. })));
        assert!(window.address_has_keys());
        assert_eq!(window.address(), "twos");
        assert_eq!(keys(&mut sent), Vec::<String>::new());
    }

    #[gpui::test]
    fn the_end_of_a_dialog_leaves_the_keys_where_the_person_went(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE]);
        window.activate();
        own_page(&mut window);
        let files = window
            .view
            .read_with(window.cx, |view, _| view.files.clone());
        window.hear(&files, asks_to_save(1, "t0"));
        for goes in ["ctrl-l", "f6", "f6 f6"] {
            (window.view).update_in(window.cx, |view, window, cx| view.focus_page(window, cx));
            press_keys(window.cx, "f6 tab enter");
            press_keys(window.cx, goes);
            let has = |window: &mut Opened| {
                (
                    window.address_has_keys(),
                    window.page_has_keys(),
                    window.card_has_keys(&files),
                )
            };
            let there = has(&mut window);
            assert_eq!(there, (goes == "ctrl-l", goes == "f6", goes == "f6 f6"));
            window.cx.simulate_new_path_selection(|_| None);
            window.cx.run_until_parked();
            assert_eq!(has(&mut window), there, "{goes}");
        }

        // Back to a button of the window, too.
        press_keys(window.cx, "tab tab tab");
        let button = window.cx.update(|window, cx| window.focused(cx));
        assert!(!window.page_has_keys() && !window.card_has_keys(&files));
        window.click("file-save-as");
        assert!(window.card_has_keys(&files));
        window.cx.simulate_new_path_selection(|_| None);
        window.cx.run_until_parked();
        assert!(window.cx.update(|window, cx| window.focused(cx)) == button);

        // Another answer does not bring them back to the dialog.
        window.click("file-save-as");
        press_keys(window.cx, "ctrl-l");
        window.click("file-no");
        assert!(window.page_has_keys());
    }

    #[gpui::test]
    fn the_end_of_the_service_leaves_the_keys_to_a_dialog(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE]);
        window.activate();
        let (own, files) = window
            .view
            .read_with(window.cx, |view, _| (view.own.clone(), view.files.clone()));
        window.hear(&files, asks_to_save(1, "t0"));
        press_keys(window.cx, "ctrl-t");
        window.click("file-save-as");
        own.update(window.cx, |own, cx| own.stop(cx));
        window.cx.run_until_parked();
        if !cfg!(windows) {
            assert!(window.card_has_keys(&files), "the dialog is still up");
        }
        window.cx.simulate_new_path_selection(|_| None);
        window.cx.run_until_parked();
        assert!(window.address_has_keys());
    }

    #[gpui::test]
    fn what_is_typed_for_a_dialog_does_not_reach_an_agents_tab(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE]);
        window.activate();
        let page = window.watch("t1");
        let mut line = window.drive(&page, "http://agent.test/");
        let files = page.read_with(window.cx, |page, _| page.files[0].clone());
        let (answers, mut answered) = mpsc::unbounded_channel();
        files.update(window.cx, |files, _| files.answer_to(answers));
        page.update_in(window.cx, |page, window, cx| page.focus.focus(window, cx));

        window.hear(&files, asks_for_a_file(1, "t1"));
        window.click("file-choose");
        // The card goes with its question, and the dialog may not.
        let end = AppRequestEnd::Cancelled;
        press_keys(window.cx, "a tab enter escape");
        window.hear(&files, News::Ended { request: 1, end });
        if !cfg!(windows) {
            press_keys(window.cx, "a tab enter escape");
        }
        window.cx.simulate_path_prompt_response(|_| None);
        window.cx.run_until_parked();
        assert_eq!(keys(&mut line.sent), Vec::<String>::new());
        press_keys(window.cx, "enter");
        assert_eq!(keys(&mut line.sent), ["Enter"]);

        window.enter("two");
        window.hear(&files, asks_for_a_file(2, "t1"));
        window.click("file-choose");
        press_keys(window.cx, "a enter");
        window.cx.simulate_path_prompt_response(|_| None);
        window.cx.run_until_parked();
        assert_eq!(answered.try_recv(), Ok((2, AppAnswer::Refuse)));
        assert!(window.address_has_keys());
        assert_eq!(window.address(), "two");
    }

    #[gpui::test]
    fn only_a_switch_by_the_person_takes_the_keys_from_a_card(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE, TWO]);
        window.activate();
        own_page(&mut window);
        let files = window
            .view
            .read_with(window.cx, |view, _| view.files.clone());
        window.hear(&files, asks_to_save(1, "t0"));
        press_keys(window.cx, "f6");
        window.change(|frame| {
            arrive(frame, "t2", TWO);
            frame.tabs.select(&Tab("t2".into()));
        });
        assert_eq!(window.address(), TWO, "a page's link opened it");
        assert!(window.card_has_keys(&files));

        for by_key in [true, false] {
            press_keys(window.cx, "f6");
            if !window.card_has_keys(&files) {
                press_keys(window.cx, "f6");
            }
            match by_key {
                true => press_keys(window.cx, "ctrl-tab"),
                false => window.click("tab-t1"),
            }
            let to = Tab(if by_key { "t0" } else { "t1" }.into());
            let select = TabCommand::Select(to.clone());
            assert_eq!(window.asked.commands(), std::slice::from_ref(&select));
            // A press already took them to the list.
            assert_eq!(window.card_has_keys(&files), by_key, "not on show yet");
            window.change(|frame| assert!(frame.tabs.select(&to)));
            window.answer(select, None);
            assert!(window.page_has_keys(), "{by_key}");
        }

        // Two switches in a row, the first of which comes to the front between.
        let show = |window: &mut Opened, tab: &str| {
            window.change(|frame| assert!(frame.tabs.select(&Tab(tab.into()))));
        };
        press_keys(window.cx, "f6 ctrl-tab ctrl-tab");
        show(&mut window, "t2");
        assert!(window.card_has_keys(&files));
        show(&mut window, "t0");
        assert!(window.page_has_keys());

        // There and back before the first one came.
        press_keys(window.cx, "f6 ctrl-tab ctrl-shift-tab");
        show(&mut window, "t1");
        assert!(window.card_has_keys(&files));
        show(&mut window, "t0");
        assert!(window.page_has_keys());

        // One that comes once a dialog is on its way.
        press_keys(window.cx, "f6 ctrl-tab");
        window.click("file-save-as");
        show(&mut window, "t1");
        assert!(window.card_has_keys(&files), "it waits for the dialog");
    }

    #[gpui::test]
    fn keys_alone_open_the_dialog_for_a_file_field(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE, TWO]);
        window.activate();
        own_page(&mut window);
        let files = window
            .view
            .read_with(window.cx, |view, _| view.files.clone());
        let want = AppWant::Files { multiple: false };
        let news = News::Asked {
            request: 1,
            tab: Tab("t1".into()),
            origin: TWO.into(),
            want,
            by_person: true,
        };
        window.hear(&files, news);
        assert!(!window.cx.did_prompt_for_paths(), "it is another tab's");
        press_keys(window.cx, "f6 tab enter");
        assert!(window.cx.did_prompt_for_paths());
    }

    #[gpui::test]
    fn a_key_held_since_the_page_had_it_is_no_answer(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE]);
        window.activate();
        own_page(&mut window);
        let files = window
            .view
            .read_with(window.cx, |view, _| view.files.clone());
        let (answers, mut answered) = mpsc::unbounded_channel();
        files.update(window.cx, |files, _| files.answer_to(answers));
        window.hear(&files, asks_to_save(1, "t0"));
        press_keys(window.cx, "f6");
        for key in ["enter", "space"] {
            window.cx.simulate_event(KeyDownEvent {
                keystroke: stroke(key),
                is_held: true,
                prefer_character_input: false,
            });
            window.cx.simulate_event(KeyUpEvent {
                keystroke: stroke(key),
            });
            assert!(answered.try_recv().is_err(), "{key}");
        }
        press_keys(window.cx, "space");
        assert_eq!(answered.try_recv(), Ok((1, AppAnswer::Refuse)));
    }

    #[gpui::test]
    fn what_the_address_has_waits_while_a_card_has_the_keys(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE]);
        window.activate();
        let files = window
            .view
            .read_with(window.cx, |view, _| view.files.clone());
        window.hear(&files, asks_to_save(1, "t0"));
        window.enter("");
        (window.view).update_in(window.cx, |view, window, cx| {
            view.accept_prefix(Prefix::Settings, window, cx);
        });
        window.cx.simulate_input("lim");
        press_keys(window.cx, "f6");
        // Something else about the tabs changes meanwhile.
        window.change(|_| ());
        assert!(window.card_has_keys(&files));
        press_keys(window.cx, "f6");
        assert_eq!(window.address(), "lim");
        let engine = (window.view).read_with(window.cx, |view, cx| {
            view.address.read(cx).prefix().cloned()
        });
        assert_eq!(engine, Some(Prefix::Settings));

        press_keys(window.cx, "f6");
        (window.view).update_in(window.cx, |view, window, cx| view.focus_page(window, cx));
        window.cx.run_until_parked();
        assert_eq!(window.address(), ONE, "the person went elsewhere");
    }

    #[gpui::test]
    fn the_page_gets_the_keys_when_what_had_them_is_gone(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE]);
        window.activate();
        own_page(&mut window);
        let files = window
            .view
            .read_with(window.cx, |view, _| view.files.clone());
        window.hear(&files, asks_to_save(1, "t0"));
        let root = (window.view).read_with(window.cx, |view, _| view.focus.clone());
        files.update_in(window.cx, |files, window, cx| {
            // A button that is not drawn any more.
            cx.focus_handle().focus(window, cx);
            files.take_keys(Some(root), window, cx);
        });
        window.cx.run_until_parked();
        assert!(window.card_has_keys(&files));
        let end = AppRequestEnd::Timeout;
        window.hear(&files, News::Ended { request: 1, end });
        assert!(window.page_has_keys());
    }

    #[gpui::test]
    fn an_address_typed_for_an_agents_tab_waits_for_a_card(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE]);
        window.activate();
        let page = window.watch("t1");
        let _line = window.drive(&page, "http://agent.test/");
        let files = page.read_with(window.cx, |page, _| page.files[0].clone());
        window.hear(&files, asks_to_save(1, "t1"));
        window.enter("two");
        press_keys(window.cx, "f6");
        assert!(window.card_has_keys(&files));
        assert_eq!(window.address(), "two");
        press_keys(window.cx, "f6");
        assert!(window.address_has_keys());
        assert_eq!(window.address(), "two");

        // To the page it goes no more than after any other way there.
        press_keys(window.cx, "f6");
        page.update_in(window.cx, |page, window, cx| page.focus.focus(window, cx));
        window.cx.run_until_parked();
        assert_eq!(window.address(), "http://agent.test/");
    }

    #[gpui::test]
    fn keys_alone_answer_a_question_of_an_agents_tab(cx: &mut TestAppContext) {
        for driving in [false, true] {
            let mut window = open(cx, &[ONE]);
            window.activate();
            let page = window.watch("t1");
            let mut line = driving.then(|| window.drive(&page, "http://agent.test/"));
            let files = page.read_with(window.cx, |page, cx| page.files_card(cx));
            assert!(files.is_none());
            let files = page.read_with(window.cx, |page, _| page.files[0].clone());
            let (answers, mut answered) = mpsc::unbounded_channel();
            files.update(window.cx, |files, _| files.answer_to(answers));
            page.update_in(window.cx, |page, window, cx| page.focus.focus(window, cx));
            for (request, keys) in [(1, "f6 enter"), (2, "tab enter")] {
                if driving && request == 2 {
                    break;
                }
                window.hear(&files, asks_to_save(request, "t1"));
                press_keys(window.cx, keys);
                let answer = answered.try_recv();
                assert_eq!(answer, Ok((request, AppAnswer::Refuse)), "{driving}");
                let has =
                    page.update_in(window.cx, |page, window, _| page.focus.is_focused(window));
                assert!(has, "{driving} {keys}");
            }
            if let Some(line) = &mut line {
                assert_eq!(keys(&mut line.sent), Vec::<String>::new());
                press_keys(window.cx, "enter");
                assert_eq!(keys(&mut line.sent), ["Enter"]);
            }
        }
    }

    #[gpui::test]
    fn each_saved_file_is_on_show_for_a_while(cx: &mut TestAppContext) {
        let window = open(cx, &[ONE]);
        let files = window
            .view
            .read_with(window.cx, |view, _| view.files.clone());
        let folder = window.state.path().to_owned();
        files.update(window.cx, |files, cx| {
            files.pretend_saving(1, folder.join("1.pdf"), cx);
            files.pretend_saving(2, folder.join("2.pdf"), cx);
        });
        // A download that takes its time gets the whole time too.
        window
            .cx
            .executor()
            .advance_clock(std::time::Duration::from_secs(60));
        window.cx.run_until_parked();
        files.update(window.cx, |files, cx| {
            files.hear(
                News::Done {
                    request: 1,
                    ok: true,
                },
                cx,
            );
            files.hear(
                News::Done {
                    request: 2,
                    ok: true,
                },
                cx,
            );
        });
        let shows = |seconds| {
            for _ in 0..seconds {
                let second = std::time::Duration::from_secs(1);
                window.cx.executor().advance_clock(second);
                window.cx.run_until_parked();
            }
            files.read_with(window.cx, |files, _| files.line())
        };
        assert!(shows(9).starts_with("“2.pdf” is in "));
        assert!(shows(3).starts_with("“1.pdf” is in "));
        assert!(shows(6).starts_with("“1.pdf” is in "));
        assert_eq!(shows(6), "");
    }

    #[gpui::test]
    fn webkit_and_other_settings_are_not_offered(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE]);
        window.enter("webk");
        assert!(window.cx.debug_bounds("suggestions").is_none());
        window.enter("wk:one.test");
        window.cx.simulate_keystrokes("enter");
        assert!(window.cx.debug_bounds("notice").is_some());
        assert_eq!(window.address(), "wk:one.test");
        for text in ["set:passwords", "set:"] {
            window.enter(text);
            window.cx.simulate_keystrokes("enter");
            window.cx.run_until_parked();
            assert_eq!(window.has_screen(), text == "set:", "{text}");
        }
        window.cx.simulate_keystrokes("escape");
        assert_eq!(window.address(), ONE, "that was no address");
    }

    fn blank_frame(image: Arc<gpui::RenderImage>, url: &str) -> super::super::Frame {
        super::super::Frame {
            image,
            css: [1280., 720.],
            revision: 1,
            url: url.into(),
        }
    }

    /// What the window sends to an agent's tab, and the state it hears of.
    struct Line {
        control: watch::Sender<Control>,
        sent: mpsc::UnboundedReceiver<Command>,
    }

    impl Opened<'_> {
        /// Goes to a tab of an agent's session.
        fn watch(&mut self, id: &str) -> Entity<WatchWindow> {
            let link = self.view.read_with(self.cx, |view, _| {
                let (tasks, svg) = (view.tasks.clone(), view.svg.clone());
                Link::new(&view.endpoint, "w1", Some(0), tasks, svg)
            });
            self.go_to(Target::Tab(link.into(), Tab(id.into())));
            self.watched().expect("the agent's tab")
        }

        /// Only an active window hears of the keys that move in it.
        fn activate(&mut self) {
            self.cx.update(|window, _| window.activate_window());
            self.cx.run_until_parked();
        }

        /// The session of the agent with those tabs, in this state.
        fn sessions(&self, state: &str) -> Vec<SessionInfo> {
            serde_json::from_value(serde_json::json!([{
                "id": "w1", "created_ms": 0, "agents": 1, "tabs": 1, "provenance": "explicit",
                "state": state, "engine": "chromium", "mode": "headless",
                "open_tabs": ["t1"],
            }]))
            .unwrap()
        }

        fn list(&mut self, sessions: Vec<SessionInfo>) {
            self.view
                .update(self.cx, |view, cx| view.list(sessions, cx));
            self.cx.run_until_parked();
        }

        fn go_to(&mut self, target: Target) {
            (self.view).update_in(self.cx, |view, window, cx| view.go_to(target, window, cx));
            self.cx.run_until_parked();
        }

        fn watched(&mut self) -> Option<Entity<WatchWindow>> {
            self.view
                .read_with(self.cx, |view, _| view.agent().cloned())
        }

        /// The person has the agent's tab on show, at `url`.
        fn drive(&mut self, page: &Entity<WatchWindow>, url: &str) -> Line {
            let image = empty_page(self.cx);
            let mut control = Control::default();
            control.driving = true;
            let (control, controls) = watch::channel(control);
            let (send, sent) = mpsc::unbounded_channel();
            let connection = super::super::Connection {
                send,
                frames: watch::channel(super::super::Feed::Waiting).1,
                control: controls,
                copies: mpsc::unbounded_channel().1,
                tasks: Vec::new(),
            };
            page.update_in(self.cx, |page, window, cx| {
                page.attach(connection, window, cx);
                page.frame = Some(blank_frame(image, url));
                page.update_control(control.borrow().clone(), window);
                cx.notify();
            });
            self.cx.run_until_parked();
            Line { control, sent }
        }

        fn click(&mut self, selector: &'static str) {
            let at = self.cx.debug_bounds(selector).expect(selector).center();
            self.cx.simulate_click(at, Modifiers::none());
            self.cx.run_until_parked();
        }
    }

    #[gpui::test]
    fn the_frame_stays_between_an_own_tab_and_an_agents(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE, TWO]);
        let parts = ["sidebar", "tab-t0", "toolbar-Back", "address", "page-area"];
        let place = |window: &mut Opened, part: &'static str| {
            let bounds = window.cx.debug_bounds(part).expect(part);
            (bounds.origin, bounds.size.height)
        };
        let before = parts.map(|part| place(&mut window, part));
        assert!(window.cx.debug_bounds("control").is_none());

        let agents = window.watch("t1");
        assert_eq!(parts.map(|part| place(&mut window, part)), before);
        assert!(window.cx.debug_bounds("control").is_some());
        assert!(!window.has_page(), "nothing drives the person's tab now");
        let keys = agents.update_in(window.cx, |page, window, _| page.focus.is_focused(window));
        assert!(keys);
        window.asked.commands();

        // A tab of theirs with the id of the agent's.
        window.click("tab-t1");
        assert_eq!(window.watched(), None);
        let select = TabCommand::Select(Tab("t1".into()));
        assert_eq!(window.asked.commands(), [select]);
        window.change(|frame| assert!(frame.tabs.select(&Tab("t1".into()))));
        assert_eq!(parts.map(|part| place(&mut window, part)), before);
        assert!(window.has_page() && window.page_has_keys());
        assert_eq!(window.address(), TWO);
        assert!(window.cx.debug_bounds("control").is_none());
        let kept = agents.read_with(window.cx, |page, _| page.tasks.len());
        assert_eq!(kept, 0, "nothing goes to the agent's tab any more");
    }

    #[gpui::test]
    fn an_own_tab_waits_until_the_agent_has_its_tab_back(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE]);
        let page = window.watch("t1");
        let mut line = window.drive(&page, "http://agent.test/");
        for (keys, says) in [
            ("ctrl-t", "Hand back and open a new tab"),
            ("ctrl-,", "Hand back and open Settings"),
        ] {
            window.cx.simulate_keystrokes(keys);
            assert_eq!(window.watched().as_ref(), Some(&page), "{keys}");
            page.read_with(window.cx, |page, _| {
                let offer = page.hand_back_offer.as_ref().unwrap();
                assert_eq!(page.offer_label(offer), says);
            });
        }
        window.asked.commands();
        for refused in [true, false] {
            window.click("tab-t0");
            assert_eq!(window.watched().as_ref(), Some(&page));
            page.read_with(window.cx, |page, _| {
                let why = "Hand back control before you leave this tab.";
                assert_eq!(page.stay_notice, Some(why));
            });
            assert!(line.sent.try_recv().is_err(), "nobody handed it back");
            window.click("hand-back-and-watch");
            assert!(matches!(line.sent.try_recv(), Ok(Command::HandBack)));
            assert_eq!(window.watched().as_ref(), Some(&page), "not before it is");
            line.control.send_modify(|control| {
                control.transition += 1;
                control.driving = refused;
                control.error = refused.then(|| "The service is busy.".into());
            });
            window.cx.run_until_parked();
            assert_eq!(window.watched().is_some(), refused);
        }
        assert!(window.has_page() && window.page_has_keys());
        assert_eq!(window.address(), ONE);
    }

    #[gpui::test]
    fn the_address_of_an_agents_tab_is_the_persons_only_while_they_have_it(
        cx: &mut TestAppContext,
    ) {
        let mut window = open(cx, &[ONE]);
        let page = window.watch("t1");
        let mut line = window.drive(&page, "http://agent.test/");
        assert_eq!(window.address(), "http://agent.test/");
        window.enter("two.test/a");
        window.cx.simulate_keystrokes("enter");
        assert_eq!(sent_to(&mut line.sent), [navigate("https://two.test/a")]);
        let keys = |window: &mut Opened| {
            page.update_in(window.cx, |page, window, _| page.focus.is_focused(window))
        };
        assert!(keys(&mut window));
        assert_eq!(window.address(), "http://agent.test/", "it is there still");
        window.click("toolbar-Back");
        assert_eq!(sent_to(&mut line.sent), [DriveInput::Back]);

        window.enter("three.test");
        window.cx.deactivate_window();
        window.cx.update(|window, _| window.activate_window());
        window.cx.run_until_parked();
        assert_eq!(
            window.address(),
            "three.test",
            "they looked it up elsewhere"
        );
        window.click("page-area");
        assert_eq!(window.address(), "http://agent.test/");
        assert!(keys(&mut window));

        // The agent gets it back while the person types.
        window.enter("three.test");
        line.control.send_modify(|control| {
            control.driving = false;
            control.transition = 1;
        });
        window.cx.run_until_parked();
        assert_eq!(window.address(), "http://agent.test/");
        window.cx.simulate_keystrokes("ctrl-l enter ctrl-r");
        window.click("toolbar-Back");
        assert!(keys(&mut window));
        assert_eq!(sent_to(&mut line.sent), []);
        assert_eq!(window.asked.commands(), [], "nor one of the person's");
    }

    #[gpui::test]
    fn closing_a_screen_shows_the_same_tab_again(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE, TWO]);
        for screen in ["settings", "history", "usage"] {
            window.click(screen);
            assert_eq!(window.screen(), screen);
            assert_eq!(frame(window.cx), window.view, "the one root view");
            window.click(screen);
            assert_eq!(window.screen(), "");
            assert_eq!(frame(window.cx), window.view);
            assert!(window.page_has_keys());
            assert_eq!(window.address(), ONE);
        }
        for screen in ["settings", "history", "usage"] {
            window.watch("t7");
            window.click(screen);
            assert_eq!(window.screen(), screen);
            assert!(window.watched().is_none(), "nothing watches it meanwhile");
            window.click(screen);
            let page = window.watched().expect("the agent's tab");
            page.read_with(window.cx, |page, _| {
                assert_eq!(
                    (page.link.session.as_str(), page.tab.0.as_str()),
                    ("w1", "t7")
                );
            });
        }
    }

    #[gpui::test]
    fn a_press_beside_a_screen_leaves_it_the_keys(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE]);
        window.activate();
        window.click("usage");
        let sidebar = window.cx.debug_bounds("sidebar").unwrap();
        let nothing = point(sidebar.center().x, gpui::px(200.));
        window.cx.simulate_click(nothing, Modifiers::none());
        window.cx.run_until_parked();
        window.cx.simulate_keystrokes("3");
        let kept = std::fs::read_to_string(window.state.path().join("usage-indicator"));
        assert_eq!(kept.unwrap(), "Both false\n");
    }

    #[gpui::test]
    fn the_frame_stays_around_a_screen(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE, TWO]);
        let place = |window: &mut Opened, part| window.cx.debug_bounds(part);
        let sidebar = place(&mut window, "sidebar").unwrap();
        for button in ["history", "usage", "settings"] {
            window.click(button);
            assert!(window.has_screen(), "{button}");
            assert!(!window.has_page(), "nothing drives the tab meanwhile");
            assert_eq!(place(&mut window, "sidebar").unwrap(), sidebar);
            assert_eq!(place(&mut window, "address"), None);
            // Settings has its sections there.
            assert_eq!(place(&mut window, "tab-t0").is_some(), button != "settings");
        }
        // Each took over the way back.
        window.click("settings");
        assert!(!window.has_screen() && window.page_has_keys());
        assert_eq!(window.address(), ONE);

        window.click("history");
        window.asked.commands();
        window.click("tab-t1");
        assert!(!window.has_screen());
        let select = TabCommand::Select(Tab("t1".into()));
        assert_eq!(window.asked.commands(), [select]);
        window.change(|frame| assert!(frame.tabs.select(&Tab("t1".into()))));
        assert!(window.page_has_keys());
        assert_eq!(window.address(), TWO);
    }

    #[gpui::test]
    fn an_unsent_address_is_there_after_a_screen(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE]);
        // On the start page of a new tab, before and after it is open.
        window.cx.simulate_keystrokes("ctrl-t");
        window.cx.simulate_input("two");
        window.cx.simulate_keystrokes("ctrl-, ctrl-,");
        assert_eq!(window.address(), "two");
        window.open_arrives("t1");
        window.cx.simulate_keystrokes("ctrl-,");
        assert!(window.has_screen());
        window.cx.simulate_keystrokes("escape");
        assert!(!window.has_screen());
        window.cx.simulate_input(" more");
        assert_eq!(window.address(), "two more", "the keys go on there");

        // The tab came while the screen was open.
        window.cx.simulate_keystrokes("ctrl-t");
        window.cx.simulate_input("three");
        window.cx.simulate_keystrokes("ctrl-,");
        window.open_arrives("t2");
        window.cx.simulate_keystrokes("escape");
        assert_eq!(window.address(), "three");

        // It came, and another one is on show by then.
        window.cx.simulate_keystrokes("ctrl-t");
        window.cx.simulate_input("lost");
        window.cx.simulate_keystrokes("ctrl-,");
        window.open_arrives("t3");
        window.change(|frame| assert!(frame.tabs.select(&Tab("t0".into()))));
        window.cx.simulate_keystrokes("escape");
        assert_eq!(window.address(), ONE);

        // An accepted prefix belongs to the address.
        window.enter("ch");
        window.cx.simulate_keystrokes("tab");
        window.cx.simulate_input("five.test");
        window.cx.simulate_keystrokes("ctrl-, escape");
        window.asked.commands();
        window.cx.simulate_keystrokes("enter");
        assert_eq!(window.asked.commands(), [TabCommand::Open(None)]);
        window.answer(TabCommand::Open(None), Some("No room."));
        assert_eq!(window.loads(), 0, "it is for a new tab");
        window.change(|frame| assert!(frame.tabs.select(&Tab("t2".into()))));
        window.cx.simulate_keystrokes("ctrl-l");
        window.enter("three");

        // A page brought up another tab meanwhile.
        window.cx.simulate_keystrokes("ctrl-,");
        window.change(|frame| assert!(frame.tabs.select(&Tab("t0".into()))));
        window.asked.commands();
        window.cx.simulate_keystrokes("escape");
        let select = TabCommand::Select(Tab("t2".into()));
        assert_eq!(window.asked.commands(), [select]);
        assert_eq!(window.address(), "three", "at once");
        // Another screen before the tab is there.
        window.cx.simulate_keystrokes("ctrl-, escape");
        assert_eq!(window.address(), "three", "again");
        window.cx.simulate_input("+");
        window.change(|_| {});
        window.change(|frame| assert!(frame.tabs.select(&Tab("t2".into()))));
        window.cx.simulate_input("1");
        assert_eq!(window.address(), "three+1", "also what comes meanwhile");

        // Ctrl+T before that tab is there.
        window.cx.simulate_keystrokes("ctrl-,");
        window.change(|frame| assert!(frame.tabs.select(&Tab("t0".into()))));
        window.cx.simulate_keystrokes("escape ctrl-t");
        assert_eq!(window.address(), "");
        window.open_arrives("t4");
        assert_eq!(window.address(), "", "it is for another tab");
        window.change(|frame| assert!(frame.tabs.select(&Tab("t2".into()))));
        window.enter("three");

        // Without its tab it goes: another one has its own address.
        window.cx.simulate_keystrokes("ctrl-,");
        window.change(|frame| {
            frame.apply(&Event::TabClosed { tab: "t2".into() });
            assert!(frame.tabs.select(&Tab("t0".into())));
        });
        window.cx.simulate_keystrokes("escape");
        assert_eq!(window.address(), ONE);
        assert!(window.page_has_keys());

        // And the start page apart from any tab.
        window.click("home-entry");
        window.cx.simulate_input("four");
        window.click("usage");
        window.click("history");
        window.click("history");
        assert!(!window.has_screen());
        assert_eq!(window.address(), "four");
        window.go_to(Target::OwnTabs);
        assert_eq!(window.loads(), 0, "nobody sent any of them");
    }

    #[gpui::test]
    fn a_screen_has_no_tab_or_address_for_the_keys(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE, TWO]);
        for screen in ["settings", "history", "usage"] {
            window.click(screen);
            window.asked.commands();
            window
                .cx
                .simulate_keystrokes("ctrl-l ctrl-w ctrl-tab ctrl-r alt-left");
            assert!(window.has_screen(), "{screen}");
            assert_eq!(window.asked.commands(), [], "{screen}");
            let typing = window.view.update_in(window.cx, |view, window, cx| {
                view.address.read(cx).has_focus(window, cx)
            });
            assert!(!typing, "nobody sees the address on {screen}");
            // Also from what is beside the screen.
            window.cx.update(|window, cx| {
                window.focus_prev(cx);
                window.focus_prev(cx);
            });
            window.cx.simulate_keystrokes("ctrl-t");
            assert!(!window.has_screen(), "{screen}");
            assert_eq!(window.asked.commands(), [TabCommand::Open(None)]);
            window.answer(TabCommand::Open(None), Some("No room."));
        }
    }

    /// Its workspace would be a session that nobody asked for, and keep the
    /// service running.
    #[gpui::test]
    fn only_a_tab_of_the_persons_makes_their_workspace(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE]);
        let own = window.view.read_with(window.cx, |view, _| view.own.clone());
        let started = |cx: &mut VisualTestContext| own.read_with(cx, |own, _| own.is_started());
        let says = |window: &mut Opened| {
            (window.view).read_with(window.cx, |view, cx| view.home.read(cx).message())
        };
        own.update(window.cx, |own, cx| own.stop(cx));
        window.cx.run_until_parked();
        window.cx.simulate_keystrokes("ctrl-,");
        window.cx.simulate_keystrokes("escape");
        assert!(!started(window.cx), "they come back to no tab");
        assert!(window.cx.debug_bounds("notice").is_some(), "it cost a tab");

        let sessions = window.sessions("active");
        window.list(Vec::new());
        window.list(sessions);
        window.click("home-entry");
        window.watch("t1");
        window.click("home-entry");
        assert!(!started(window.cx), "nor does anything else");
        let after = Some("Local dev servers show here once you open a tab.");
        assert_eq!(says(&mut window), after);
        window.cx.simulate_keystrokes("ctrl-t");
        assert!(started(window.cx));
        assert_ne!(says(&mut window), after);
    }

    #[gpui::test]
    fn an_address_the_service_stopped_for_waits_without_a_workspace(cx: &mut TestAppContext) {
        let mut window = open(cx, &[]);
        window.enter("two.test");
        window.cx.simulate_keystrokes("enter");
        window.cx.simulate_keystrokes("ctrl-,");
        let own = window.view.read_with(window.cx, |view, _| view.own.clone());
        own.update(window.cx, |own, cx| own.stop(cx));
        window.cx.run_until_parked();
        window.cx.simulate_keystrokes("escape");
        window.cx.run_until_parked();
        let started = |cx: &mut VisualTestContext| own.read_with(cx, |own, _| own.is_started());
        assert!(!started(window.cx));
        assert_eq!(window.address(), "https://two.test/");
        assert!(window.cx.debug_bounds("notice").is_some(), "it says why");
        window.cx.simulate_keystrokes("enter");
        assert!(started(window.cx), "and is the person's to send again");
    }

    #[gpui::test]
    fn what_the_person_types_stays_when_the_service_stops(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE]);
        let own = window.view.read_with(window.cx, |view, _| view.own.clone());
        window.enter("two.test");
        own.update(window.cx, |own, cx| own.stop(cx));
        window.cx.run_until_parked();
        assert_eq!(window.address(), "two.test");
        window.cx.simulate_keystrokes("enter");
        assert!(own.read_with(window.cx, |own, _| own.is_started()));
        assert_eq!(window.address(), "two.test");
    }

    #[gpui::test]
    fn the_address_of_a_page_goes_when_the_service_stops(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE]);
        assert_eq!(window.address(), ONE);
        let own = window.view.read_with(window.cx, |view, _| view.own.clone());
        own.update(window.cx, |own, cx| own.stop(cx));
        window.cx.run_until_parked();
        assert_eq!(window.address(), "");
    }

    /// A press on `selector` that ends after `meanwhile`.
    fn press<R>(
        window: &mut Opened,
        selector: &'static str,
        meanwhile: impl FnOnce(&mut Opened) -> R,
    ) -> R {
        let at = window.cx.debug_bounds(selector).expect(selector).center();
        let left = MouseButton::Left;
        window.cx.simulate_mouse_down(at, left, Modifiers::none());
        let done = meanwhile(window);
        window.cx.run_until_parked();
        let now = window.cx.debug_bounds(selector).expect(selector);
        assert!(now.contains(&at), "{selector} is still under the pointer");
        // After a key GPUI takes the pointer for nowhere until it moves.
        window.cx.simulate_mouse_move(at, left, Modifiers::none());
        window.cx.simulate_mouse_up(at, left, Modifiers::none());
        window.cx.run_until_parked();
        done
    }

    #[gpui::test]
    fn a_press_does_only_what_it_began_on(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE, TWO]);
        // Its page is another one by the release.
        let mut sent = press(&mut window, "toolbar-Reload", |window| {
            window.change(|frame| assert!(frame.tabs.select(&Tab("t1".into()))));
            window.page_commands()
        });
        assert_eq!(sent_to(&mut sent), []);
        window.click("toolbar-Reload");
        assert_eq!(sent_to(&mut sent), [DriveInput::Reload]);

        let page = window.watch("t1");
        let mut line = window.drive(&page, "http://agent.test/");
        // Their control ended by itself, and the button would take it again.
        press(&mut window, "control", |_| {
            line.control.send_modify(|control| {
                control.driving = false;
                control.transition += 1;
            });
        });
        assert!(line.sent.try_recv().is_err());

        // The keys asked for something else than the tab.
        let mut line = window.drive(&page, "http://agent.test/");
        window.click("tab-t0");
        press(&mut window, "hand-back-and-watch", |window| {
            window.cx.simulate_keystrokes("ctrl-,");
        });
        page.read_with(window.cx, |page, _| {
            let offer = page.hand_back_offer.as_ref().unwrap();
            assert_eq!(page.offer_label(offer), "Hand back and open Settings");
        });
        assert!(line.sent.try_recv().is_err(), "nobody handed it back");
        window.click("hand-back-and-watch");
        assert!(matches!(line.sent.try_recv(), Ok(Command::HandBack)));
    }

    #[gpui::test]
    fn a_press_on_the_start_page_ends_nothing_in_a_screen(cx: &mut TestAppContext) {
        let mut window = open(cx, &["about:blank"]);
        window.change(|frame| {
            let site = serde_json::json!([{
                "project": null,
                "servers": [{ "label": "Shop", "url": "http://localhost:3000/", "up": true }],
            }]);
            frame.dev_servers = DevServers::Available(serde_json::from_value(site).unwrap());
        });
        let typing = |window: &mut Opened| {
            window.view.update_in(window.cx, |view, window, cx| {
                view.address.read(cx).has_focus(window, cx)
            })
        };
        click_undrawn(&mut window, "home-url-0", |view, window, cx| {
            view.go_to(Target::Settings(None), window, cx);
        });
        assert!(window.has_screen());
        assert_eq!(window.asked.commands(), []);
        // The same for a press on Grid or List.
        window.view.update(window.cx, |view, cx| {
            view.home.update(cx, |_, cx| {
                cx.emit(HomeEvent::Layout {
                    layout: crate::ui::home::Layout::Grid,
                    changed: false,
                });
            });
        });
        window.cx.run_until_parked();
        assert!(!typing(&mut window), "nobody sees the address");
        window.cx.simulate_keystrokes("escape");
        assert!(window.shows_home() && typing(&mut window));
        window.click("home-url-0");
        assert_eq!(window.loads(), 1, "a whole click opens it");
    }

    #[gpui::test]
    fn the_keys_of_a_screen_close_it_from_the_sidebar_too(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE]);
        for (screen, keys) in [
            ("history", "ctrl-h"),
            ("usage", "ctrl-u"),
            ("usage", "escape"),
            ("settings", "escape"),
        ] {
            window.click(screen);
            window.cx.update(|window, cx| {
                window.focus_prev(cx);
            });
            window.cx.simulate_keystrokes(keys);
            assert!(!window.has_screen(), "{screen}: {keys}");
            assert!(window.page_has_keys());
        }
    }

    /// A click on `selector` whose release comes after `change` and before the
    /// next drawing.
    fn click_undrawn(
        window: &mut Opened,
        selector: &'static str,
        change: impl FnOnce(&mut BrowserWindow, &mut Window, &mut Context<BrowserWindow>),
    ) {
        let at = window.cx.debug_bounds(selector).expect(selector).center();
        let left = MouseButton::Left;
        window.cx.simulate_mouse_down(at, left, Modifiers::none());
        let view = window.view.clone();
        window.cx.update(|window, cx| {
            view.update(cx, |view, cx| change(view, window, cx));
            let release = gpui::MouseUpEvent {
                button: left,
                position: at,
                click_count: 1,
                ..Default::default()
            };
            window.dispatch_event(gpui::PlatformInput::MouseUp(release), cx);
        });
        window.cx.run_until_parked();
    }

    #[gpui::test]
    fn a_release_before_the_next_drawing_does_only_what_was_drawn(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE, TWO]);
        let mut sent = window.page_commands();
        click_undrawn(&mut window, "toolbar-Reload", |_, _, _| {});
        assert_eq!(sent_to(&mut sent), [DriveInput::Reload]);
        let ends = |window: &mut Opened| {
            for loading in [true, false] {
                window.change(|frame| frame.tabs.tab_mut("t0").unwrap().loading = loading);
            }
        };
        ends(&mut window);
        click_undrawn(&mut window, "toolbar-Reload", |view, window, cx| {
            view.go(navigate(TWO), window, cx);
        });
        assert_eq!(sent_to(&mut sent), [navigate(TWO)], "it goes on");
        click_undrawn(&mut window, "toolbar-Stop", |view, window, cx| {
            view.go(navigate(ONE), window, cx);
        });
        assert_eq!(sent_to(&mut sent), [navigate(ONE)], "so does the next");
        ends(&mut window);
        let (send, mut sent) = mpsc::unbounded_channel();
        click_undrawn(&mut window, "toolbar-Reload", |view, window, cx| {
            view.own.update(cx, |own, cx| {
                own.change(|frame| assert!(frame.tabs.select(&Tab("t1".into()))), cx);
            });
            view.sync(window, cx);
            let page = view.page.clone().expect("the page of the other tab");
            page.update(cx, |page, _| page.send = send);
        });
        assert_eq!(sent_to(&mut sent), [], "another tab is on show");
        click_undrawn(&mut window, "toolbar-Reload", |view, window, cx| {
            view.go_to(Target::NewTab(None), window, cx);
        });
        assert!(!window.has_page(), "a new one is on its way");

        let page = window.watch("t1");
        let changes: [fn(&mut WatchWindow); 2] = [
            |page| page.control.driving = false,
            |page| page.tab = Tab("t2".into()),
        ];
        for change in changes {
            let mut line = window.drive(&page, "http://agent.test/");
            click_undrawn(&mut window, "control", |_, _, cx| {
                page.update(cx, |page, _| change(page));
            });
            assert!(line.sent.try_recv().is_err());
        }

        let mut line = window.drive(&page, "http://agent.test/");
        window.click("tab-t0");
        click_undrawn(&mut window, "hand-back-and-watch", |_, _, cx| {
            page.update(cx, |page, _| page.hand_back_offer = Some(Target::Home));
        });
        assert!(line.sent.try_recv().is_err(), "nobody chose that one");
        click_undrawn(&mut window, "hand-back-and-watch", |_, _, _| {});
        assert!(matches!(line.sent.try_recv(), Ok(Command::HandBack)));
    }

    #[gpui::test]
    fn a_tab_that_stays_open_after_all_is_still_there_to_go_to(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE, TWO]);
        let page = window.watch("t1");
        let t1 = Tab("t1".into());
        let close = |window: &mut Opened| {
            (window.view).update_in(window.cx, |view, window, cx| {
                view.close_tab(&t1, window, cx)
            });
            window.cx.run_until_parked();
        };
        let refused = |window: &mut Opened| {
            window.answer(TabCommand::Close(t1.clone()), Some("Someone else has it."));
        };
        let hand_back = |window: &mut Opened, line: &mut Line| {
            window.click("hand-back-and-watch");
            assert!(matches!(line.sent.try_recv(), Ok(Command::HandBack)));
            line.control.send_modify(|control| {
                control.transition += 1;
                control.driving = false;
            });
            window.cx.run_until_parked();
        };
        let says = |window: &mut Opened| page.read_with(window.cx, |page, _| page.stay_notice);

        let mut line = window.drive(&page, "http://agent.test/");
        window.click("tab-t1");
        close(&mut window);
        refused(&mut window);
        // The next one ends while the tab is on its way out.
        close(&mut window);
        hand_back(&mut window, &mut line);
        assert_eq!(window.watched().as_ref(), Some(&page), "nobody knows yet");
        assert_eq!(says(&mut window), None);
        window.change(|frame| frame.apply(&Event::TabClosed { tab: "t1".into() }));
        assert_eq!(window.watched().as_ref(), Some(&page));
        assert_eq!(says(&mut window), Some(CLOSED_MEANWHILE));

        window.change(|frame| arrive(frame, "t1", TWO));
        for stays in [true, false] {
            let mut line = window.drive(&page, "http://agent.test/");
            window.click("tab-t1");
            close(&mut window);
            hand_back(&mut window, &mut line);
            window.asked.commands();
            if stays {
                // The person chooses the tab on show while the answer is out.
                assert_eq!(window.watch("t1"), page);
            }
            refused(&mut window);
            assert_eq!(window.watched().is_some(), stays);
            let goes = [TabCommand::Select(t1.clone())];
            assert_eq!(window.asked.commands(), if stays { &[][..] } else { &goes });
        }
    }

    #[gpui::test]
    fn a_session_that_got_the_id_since_never_has_the_tab_names_of_the_old_one(
        cx: &mut TestAppContext,
    ) {
        let mut window = open(cx, &[]);
        let page = window.watch("t1");
        page.update(window.cx, |page, cx| {
            page.tabs = Some(vec![SessionTab::new(
                "t1",
                "Accounts",
                "http://agent.test/",
            )]);
            cx.notify();
        });
        let mut sessions = window.sessions("active");
        window.list(sessions.clone());
        assert!(window.cx.debug_bounds("watched-tab").is_some());
        sessions[0].created_ms += 1;
        window.list(sessions);
        assert!(window.cx.debug_bounds("watched-tab").is_none());
    }

    #[gpui::test]
    fn a_hand_back_for_a_tab_that_closed_stays_and_says_why(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE, TWO]);
        let page = window.watch("t1");
        let mut line = window.drive(&page, "http://agent.test/");
        window.click("tab-t1");
        window.change(|frame| frame.apply(&Event::TabClosed { tab: "t0".into() }));
        assert!(window.cx.debug_bounds("hand-back-and-watch").is_some());
        window.change(|frame| frame.apply(&Event::TabClosed { tab: "t1".into() }));
        assert!(window.cx.debug_bounds("hand-back-and-watch").is_none());
        page.read_with(window.cx, |page, _| assert_eq!(page.stay_notice, None));

        window.change(|frame| arrive(frame, "t2", ONE));
        window.click("tab-t2");
        window.click("hand-back-and-watch");
        assert!(matches!(line.sent.try_recv(), Ok(Command::HandBack)));
        window.change(|frame| frame.apply(&Event::TabClosed { tab: "t2".into() }));
        line.control.send_modify(|control| {
            control.transition += 1;
            control.driving = false;
        });
        window.cx.run_until_parked();
        assert_eq!(window.watched().as_ref(), Some(&page));
        page.read_with(window.cx, |page, _| {
            assert_eq!(page.stay_notice, Some(CLOSED_MEANWHILE));
        });
    }

    /// The text that an input method commits now.
    fn commit(window: &mut Opened, text: &str) {
        let committed = Keystroke {
            key: "process".into(),
            key_char: Some(text.into()),
            ..Keystroke::default()
        };
        (window.cx).update(|window, cx| window.dispatch_keystroke(committed, cx));
        window.cx.run_until_parked();
    }

    fn mark_in_address(window: &mut Opened) {
        window.cx.simulate_keystrokes("ctrl-l");
        let input =
            (window.view).read_with(window.cx, |view, cx| view.address.read(cx).input().clone());
        input.update_in(window.cx, |input, window, cx| {
            input.replace_and_mark_text_in_range(None, "に", None, window, cx);
        });
        window.cx.run_until_parked();
    }

    fn mark_in_page(window: &mut Opened, page: &Entity<WatchWindow>) {
        page.update_in(window.cx, |page, window, cx| {
            page.replace_and_mark_text_in_range(None, "に", None, window, cx);
        });
        window.cx.run_until_parked();
    }

    fn typed(sent: &mut mpsc::UnboundedReceiver<Command>) -> Vec<String> {
        std::iter::from_fn(|| sent.try_recv().ok())
            .filter_map(|command| match command {
                Command::Input(DriveInput::Text { text })
                | Command::Press(DriveInput::Text { text }, _) => Some(text),
                _ => None,
            })
            .collect()
    }

    #[gpui::test]
    fn what_was_composed_in_the_address_goes_to_no_page_or_prompt(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE]);
        window.activate();
        let page = window.watch("t1");
        let mut line = window.drive(&page, "http://agent.test/");
        mark_in_address(&mut window);
        window.click("page-area");
        typed(&mut line.sent);
        commit(&mut window, "日本");
        assert_eq!(typed(&mut line.sent), [""; 0], "it was for the address");
        assert_eq!(window.address(), "http://agent.test/");
        commit(&mut window, "語");
        assert_eq!(typed(&mut line.sent), ["語"]);

        // GPUI ends it before a press that goes into the page.
        mark_in_address(&mut window);
        let input =
            (window.view).read_with(window.cx, |view, cx| view.address.read(cx).input().clone());
        window.cx.update(|window, cx| {
            input.update(cx, |input, cx| input.unmark_text(window, cx));
            page.read(cx).focus.clone().focus(window, cx);
        });
        window.cx.run_until_parked();
        typed(&mut line.sent);
        commit(&mut window, "語");
        assert_eq!(typed(&mut line.sent), ["語"], "the next key is the page's");

        // A prompt of the page takes the keys meanwhile.
        mark_in_address(&mut window);
        page.update_in(window.cx, |page, window, cx| {
            page.update_control(asked(true), window);
            page.dialog_input
                .show(Instant::now() - Duration::from_secs(1));
            page.focus.focus(window, cx);
            cx.notify();
        });
        window.cx.run_until_parked();
        let answer = |window: &mut Opened| {
            page.read_with(window.cx, |page, _| {
                page.prompt.as_ref().unwrap().line.text().to_owned()
            })
        };
        commit(&mut window, "日本");
        assert_eq!(answer(&mut window), "");
        commit(&mut window, "語");
        assert_eq!(answer(&mut window), "語");
    }

    #[gpui::test]
    fn what_was_composed_in_a_page_goes_to_no_address_or_other_tab(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE]);
        window.activate();
        let page = window.watch("t1");
        let _line = window.drive(&page, "http://agent.test/");
        mark_in_page(&mut window, &page);
        window.cx.simulate_keystrokes("ctrl-l");
        commit(&mut window, "日本");
        assert_eq!(window.address(), "http://agent.test/");
        commit(&mut window, "語");
        assert_eq!(window.address(), "語");

        // Without a field for text the system ends it, and tells nobody.
        window.cx.simulate_keystrokes("escape");
        mark_in_page(&mut window, &page);
        page.update(window.cx, |page, cx| {
            page.control.driving = false;
            cx.notify();
        });
        window.cx.run_until_parked();
        window.go_to(Target::Home);
        commit(&mut window, "日本");
        assert_eq!(window.address(), "日本", "nothing waits for its end");

        // The person's page is gone when the address of the new tab has the
        // keys.
        window.go_to(Target::OwnTabs);
        let own = own_page(&mut window);
        mark_in_page(&mut window, &own);
        window.cx.simulate_keystrokes("ctrl-t");
        commit(&mut window, "日本");
        assert_eq!(window.address(), "");
        commit(&mut window, "語");
        assert_eq!(window.address(), "語");
    }

    #[gpui::test]
    fn what_was_composed_in_the_address_goes_to_no_other_tabs(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE, "about:blank"]);
        window.activate();
        for to in ["a blank tab", "the start page", "a new tab"] {
            window.go_to(Target::OwnTabs);
            window.change(|frame| assert!(frame.tabs.select(&Tab("t0".into()))));
            assert_eq!(window.address(), ONE);
            mark_in_address(&mut window);
            match to {
                "a blank tab" => {
                    window.change(|frame| assert!(frame.tabs.select(&Tab("t1".into()))));
                }
                "the start page" => window.go_to(Target::Home),
                _ => window.cx.simulate_keystrokes("ctrl-t"),
            }
            assert_eq!(window.address(), "", "{to}");
            commit(&mut window, "日本");
            assert_eq!(window.address(), "", "{to}");
            // The next one is this tab's.
            let input = (window.view)
                .read_with(window.cx, |view, cx| view.address.read(cx).input().clone());
            input.update_in(window.cx, |input, window, cx| {
                input.replace_and_mark_text_in_range(None, "ご", None, window, cx);
            });
            window.cx.run_until_parked();
            commit(&mut window, "語");
            assert_eq!(window.address(), "語", "{to}");
        }
    }

    /// The person drives their own tab on show.
    fn own_page(window: &mut Opened) -> Entity<WatchWindow> {
        let page = window
            .view
            .read_with(window.cx, |view, _| view.page.clone());
        let page = page.expect("their page");
        let image = empty_page(window.cx);
        page.update(window.cx, |page, cx| {
            page.pending = None;
            page.control.driving = true;
            page.frame = Some(blank_frame(image, ONE));
            cx.notify();
        });
        window.cx.run_until_parked();
        page
    }

    #[gpui::test]
    fn an_own_page_works_on_after_a_composition_the_address_ended(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE]);
        window.activate();
        let page = own_page(&mut window);
        let mut sent = window.page_commands();
        mark_in_page(&mut window, &page);
        window.cx.simulate_keystrokes("ctrl-l");
        assert_eq!(typed(&mut sent), ["に"], "the page keeps it");
        commit(&mut window, "日本");
        assert_eq!(window.address(), ONE);

        window.cx.simulate_keystrokes("escape a f5");
        assert_eq!(typed(&mut sent), ["a"], "and gets nothing twice");
        window
            .cx
            .simulate_resize(gpui::size(gpui::px(900.), gpui::px(600.)));
        window.cx.run_until_parked();
        window.cx.executor().advance_clock(Duration::from_secs(1));
        window.cx.run_until_parked();
        let sizes = std::iter::from_fn(|| sent.try_recv().ok());
        let sizes = sizes.filter(|sent| matches!(sent, Command::View { .. }));
        assert_eq!(sizes.count(), 1);

        // A page that takes no input just then loses it.
        mark_in_page(&mut window, &page);
        page.update(window.cx, |page, _| page.control.opening = true);
        window.cx.simulate_keystrokes("ctrl-l");
        page.update(window.cx, |page, _| page.control.opening = false);
        typed(&mut sent);
        window.cx.simulate_keystrokes("f5");
        assert_eq!(typed(&mut sent), [""; 0]);
    }

    #[gpui::test]
    fn undo_works_on_in_an_address_left_while_composing(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE]);
        window.activate();
        window.enter("one");
        let input =
            (window.view).read_with(window.cx, |view, cx| view.address.read(cx).input().clone());
        input.update_in(window.cx, |input, window, cx| {
            input.replace_and_mark_text_in_range(None, "に", None, window, cx);
        });
        window.cx.run_until_parked();
        (window.view).update_in(window.cx, |view, window, cx| view.focus_page(window, cx));
        window.cx.run_until_parked();
        assert_eq!(window.address(), "oneに");
        let edits = (window.view).read_with(window.cx, |view, cx| view.address.read(cx).has_edit());
        assert!(!edits, "no suggestions for a field without the keys");
        (window.view).update_in(window.cx, |view, window, cx| {
            view.focus_address(false, window, cx);
        });
        window.cx.simulate_keystrokes("ctrl-z");
        assert_eq!(window.address(), "one");
    }

    #[gpui::test]
    fn the_open_list_never_hides_where_the_keys_are(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE]);
        let size = gpui::size(gpui::px(420.), gpui::px(260.));
        window.cx.simulate_resize(size);
        window.activate();
        window.cx.update(|_, cx| theme::set_interface_size(150, cx));
        let sessions = window.sessions("active");
        window.list(sessions);
        let opens = |window: &mut Opened| {
            window.click("sessions");
            assert!(window.cx.debug_bounds("agents").is_some());
        };
        let closed = |window: &mut Opened, how: &str| {
            assert!(window.cx.debug_bounds("agents").is_none(), "{how}");
            let sidebar = window
                .view
                .read_with(window.cx, |view, _| view.sidebar.clone());
            let typed = sidebar.update_in(window.cx, |view, window, _| view.has_keys(window));
            assert!(!typed, "{how}");
        };
        for keys in ["ctrl-t", "ctrl-l", "escape"] {
            opens(&mut window);
            window.cx.simulate_keystrokes(keys);
            window.cx.run_until_parked();
            closed(&mut window, keys);
        }
        opens(&mut window);
        window.click("home-entry");
        closed(&mut window, "Home");
        opens(&mut window);
        // The person is in another app when it comes.
        window.cx.deactivate_window();
        let page = window.watch("t1");
        closed(&mut window, "an alert");
        window.activate();

        let _line = window.drive(&page, "http://agent.test/");
        for refused in ["home-entry", "ctrl-t", "ctrl-alt-h"] {
            opens(&mut window);
            match refused {
                "home-entry" => window.click(refused),
                keys => window.cx.simulate_keystrokes(keys),
            }
            window.cx.run_until_parked();
            closed(&mut window, refused);
            let keys = page.update_in(window.cx, |page, window, _| page.focus.is_focused(window));
            assert!(keys, "{refused}");
        }
        window.cx.update(|_, cx| theme::set_interface_size(100, cx));
    }

    #[gpui::test]
    fn the_page_says_that_its_session_is_about_to_end_until_undo(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE]);
        let sessions = window.sessions("active");
        window.list(sessions);
        let page = window.watch("t1");
        let _line = window.drive(&page, "http://agent.test/");
        let says = |window: &mut Opened| window.cx.debug_bounds("session-ends").is_some();
        assert!(!says(&mut window));
        // Someone else can end it, too.
        for (state, says_so) in [("ending", true), ("active", false)] {
            let sessions = window.sessions(state);
            window.list(sessions);
            assert_eq!(says(&mut window), says_so, "{state}");
        }
        window.click("end-w1-hint");
        assert!(says(&mut window));
        window.click("undo-end");
        assert!(!says(&mut window));
        // The service has yet to do it.
        let sessions = window.sessions("ending");
        window.list(sessions);
        assert!(!says(&mut window));
    }

    #[gpui::test]
    fn an_offer_does_not_hide_that_the_session_is_about_to_end(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE]);
        let small = gpui::size(gpui::px(420.), gpui::px(260.));
        window.cx.simulate_resize(small);
        window.cx.update(|_, cx| theme::set_interface_size(150, cx));
        let sessions = window.sessions("active");
        window.list(sessions);
        let page = window.watch("t1");
        let _line = window.drive(&page, "http://agent.test/");
        window.cx.simulate_keystrokes("ctrl-t");
        let offer = window.cx.debug_bounds("hand-back-and-watch");
        assert!(offer.is_some());

        let hold = |window: &mut Opened, press| {
            page.update(window.cx, |page, cx| {
                page.press = press;
                cx.notify();
            });
            window.cx.run_until_parked();
        };
        let pressed = super::super::LeftPress {
            count: 1,
            other_button_released: false,
        };
        hold(&mut window, Some(pressed));
        let sessions = window.sessions("ending");
        window.list(sessions);
        assert_eq!(
            window.cx.debug_bounds("session-ends"),
            None,
            "the page moves"
        );
        hold(&mut window, None);
        let says = window.cx.debug_bounds("session-ends").expect("the line");
        assert!(says.bottom() <= small.height, "{says:?}");
        assert_eq!(window.cx.debug_bounds("hand-back-and-watch"), offer);
        window.cx.update(|_, cx| theme::set_interface_size(100, cx));
    }

    #[gpui::test]
    fn no_other_session_is_marked_beside_the_one_on_show(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE]);
        let mut sessions = window.sessions("active");
        sessions.extend(window.sessions("active"));
        sessions[1].id = "w2".into();
        window.list(sessions);
        let marked = |window: &mut Opened| {
            window.view.read_with(window.cx, |view, cx| {
                match view.sidebar.read(cx).selected(cx) {
                    Some(Selected::Here(session)) => Some(session.id),
                    _ => None,
                }
            })
        };
        let first = window.watch("t1");
        assert_eq!(marked(&mut window).as_deref(), Some("w1"));

        // The command line names a session by the id alone.
        let link = |made| {
            move |page: &WatchWindow, _: &gpui::App| {
                let link = page.link.clone();
                Link::new(link.home.endpoint(), "w2", made, link.tasks, link.svg)
            }
        };
        let known = first.read_with(window.cx, link(Some(0)));
        let link = first.read_with(window.cx, link(None));
        window.go_to(Target::Tab(link.into(), Tab("t1".into())));
        assert_eq!(marked(&mut window), None);
        let page = window.watched().expect("the tab it named");
        page.update(window.cx, |page, cx| {
            page.link = known;
            cx.notify();
        });
        window.cx.run_until_parked();
        assert_eq!(marked(&mut window).as_deref(), Some("w2"));
        window.click("home-entry");
        assert_eq!(marked(&mut window).as_deref(), Some("w2"), "and once left");
    }

    #[gpui::test]
    fn the_start_page_goes_nowhere_for_a_tab_behind_it(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE]);
        window.change(|frame| {
            let row = frame.tabs.tab_mut("t0").unwrap();
            (row.can_go_back, row.can_go_forward) = (true, true);
        });
        let goes = |window: &mut Opened| {
            window.view.read_with(window.cx, |view, cx| {
                [DriveInput::Back, DriveInput::Forward].map(|input| view.can_go(&input, cx))
            })
        };
        assert_eq!(goes(&mut window), [true; 2]);
        window.click("home-entry");
        assert_eq!(goes(&mut window), [false; 2]);
        // A blank tab of theirs shows the start page, too, and can go back.
        window.go_to(Target::OwnTabs);
        window.change(|frame| frame.tabs.tab_mut("t0").unwrap().url = "about:blank".into());
        assert!(window.shows_home());
        assert_eq!(goes(&mut window), [true; 2]);
    }

    #[gpui::test]
    fn no_shortcut_moves_the_page_under_a_drag(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE]);
        let page = window.watch("t1");
        page.update(window.cx, |page, _| {
            let tabs = ["t1", "t2"].map(|id| SessionTab::new(id, id, "http://agent.test/"));
            page.tabs = Some(tabs.into());
        });
        let _line = window.drive(&page, "http://agent.test/");
        for keys in ["ctrl-t", "ctrl-,", "ctrl-tab"] {
            // Held, held with another button released since, and not held.
            for (other_button_released, acts) in
                [(Some(false), false), (Some(true), true), (None, true)]
            {
                let press =
                    other_button_released.map(|other_button_released| super::super::LeftPress {
                        count: 1,
                        other_button_released,
                    });
                page.update(window.cx, |page, _| page.press = press);
                window.cx.simulate_keystrokes(keys);
                let offers = page.read_with(window.cx, |page, _| page.hand_back_offer.is_some());
                assert_eq!(offers, acts, "{keys} {other_button_released:?}");
                page.update(window.cx, |page, _| page.clear_stay_notice());
            }
        }
    }

    #[gpui::test]
    fn the_list_shows_that_it_has_the_keys_with_a_session_chosen(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE]);
        let sessions = window.sessions("active");
        window.list(sessions);
        window.watch("t1");
        let sidebar = window
            .view
            .read_with(window.cx, |view, _| view.sidebar.clone());
        let chosen = sidebar.read_with(window.cx, |view, cx| view.selected(cx));
        assert!(chosen.is_some());
        assert!(window.cx.debug_bounds("list-has-keys").is_none());
        sidebar.update_in(window.cx, |view, window, cx| view.enter(window, cx));
        window.cx.run_until_parked();
        assert!(window.cx.debug_bounds("list-has-keys").is_some());
    }

    /// The service tells the address no more when it stops.
    #[gpui::test]
    fn the_address_stays_when_the_service_stops(cx: &mut TestAppContext) {
        let image = empty_page(cx);
        let mut window = open(cx, &[ONE]);
        for driving in [true, false] {
            let page = window.watch(if driving { "t1" } else { "t2" });
            let mut control = Control::default();
            control.driving = driving;
            let (_control, controls) = watch::channel(control.clone());
            let (frames, feed) = watch::channel(Feed::Waiting);
            let connection = Connection {
                send: mpsc::unbounded_channel().0,
                frames: feed,
                control: controls,
                copies: mpsc::unbounded_channel().1,
                tasks: Vec::new(),
            };
            page.update_in(window.cx, |page, window, cx| {
                page.attach(connection, window, cx);
                page.update_control(control, window);
            });
            for url in ["http://agent.test/", ""] {
                let frame = blank_frame(image.clone(), url);
                frames.send_replace(Feed::Frame(frame));
                window.cx.run_until_parked();
            }
            frames.send_replace(Feed::Ended("The browser service stopped.".into()));
            window.cx.run_until_parked();
            page.read_with(window.cx, |page, _| {
                assert!(page.ended.is_some());
                assert_eq!(page.address(), "http://agent.test/", "{driving}");
            });
        }
    }

    #[gpui::test]
    fn the_keys_for_tabs_stay_in_the_agents_session(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE, TWO]);
        let page = window.watch("t1");
        window.asked.commands();
        page.update(window.cx, |page, cx| {
            let tabs = ["t1", "t2"].map(|id| SessionTab::new(id, id, ""));
            page.tabs = Some(tabs.to_vec());
            cx.notify();
        });
        window.cx.simulate_keystrokes("ctrl-tab");
        let tab = page.read_with(window.cx, |page, _| page.tab.0.clone());
        assert_eq!((window.watched(), tab.as_str()), (Some(page), "t2"));
        window.cx.simulate_keystrokes("ctrl-w");
        assert_eq!(window.asked.commands(), []);
    }

    #[gpui::test]
    fn the_smallest_window_opens_the_sessions_over_the_page(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE]);
        window
            .cx
            .simulate_resize(gpui::size(gpui::px(420.), gpui::px(260.)));
        let session = |requests: serde_json::Value| {
            serde_json::from_value(serde_json::json!([{
                "id": "w1", "created_ms": 0, "agents": 1, "tabs": 1, "provenance": "explicit",
                "state": "active", "engine": "chromium", "mode": "headless",
                "open_tabs": ["t1"], "human_requests": requests,
            }]))
            .unwrap()
        };
        let list = |window: &mut Opened, sessions| {
            window
                .view
                .update(window.cx, |view, cx| view.list(sessions, cx));
            window.cx.run_until_parked();
        };
        list(&mut window, session(serde_json::json!([])));
        assert!(window.cx.debug_bounds("agents").is_none());
        assert!(window.cx.debug_bounds("sessions-ask").is_none());
        let asks = serde_json::json!([
            {"tab": "t1", "request": "h1", "reason": "login", "detail": "", "since_ms": 0},
        ]);
        list(&mut window, session(asks));
        assert!(window.cx.debug_bounds("sessions-ask").is_some());
        for percent in crate::INTERFACE_SIZES {
            window
                .cx
                .update(|_, cx| theme::set_interface_size(percent, cx));
            window.cx.run_until_parked();
            window.click("sessions");
            let list = window.cx.debug_bounds("agents").expect("the list");
            let row = window.cx.debug_bounds("open-w1").expect("its tab");
            assert!(list.right() <= gpui::px(420.), "{percent}: {list:?}");
            assert!(list.contains(&row.origin), "{percent}: {row:?}");
            assert!(row.bottom() <= gpui::px(260.), "{percent}: {row:?}");
            window.click("sessions");
            assert!(window.cx.debug_bounds("agents").is_none());
            assert!(window.page_has_keys());
        }
        window.cx.update(|_, cx| theme::set_interface_size(100, cx));
        window.cx.run_until_parked();
        window.click("sessions");
        window.click("open-w1");
        assert!(window.watched().is_some());
        assert!(window.cx.debug_bounds("agents").is_none(), "it closes");
    }

    fn stroke(keys: &'static str) -> Keystroke {
        Keystroke::parse(keys).unwrap()
    }

    #[test]
    fn a_browsers_tab_keys_switch_and_others_stay_with_the_page() {
        assert_eq!(tab_shortcut(&stroke("ctrl-tab")), Some(true));
        assert_eq!(tab_shortcut(&stroke("ctrl-shift-tab")), Some(false));
        assert_eq!(tab_shortcut(&stroke("ctrl-pagedown")), Some(true));
        assert_eq!(tab_shortcut(&stroke("ctrl-pageup")), Some(false));
        for page in ["tab", "shift-tab", "pagedown", "ctrl-alt-tab", "ctrl-a"] {
            assert_eq!(tab_shortcut(&stroke(page)), None, "{page}");
        }
    }

    #[test]
    fn only_a_browsers_own_shortcuts_are_kept_from_the_page() {
        let shortcut = |keys| address_shortcut(&stroke(keys));
        let go = |input| Some(Shortcut::Go(input));
        assert_eq!(shortcut("ctrl-l"), Some(Shortcut::EditAddress));
        assert_eq!(shortcut("ctrl-r"), go(DriveInput::Reload));
        assert_eq!(shortcut("f5"), go(DriveInput::Reload));
        assert_eq!(shortcut("alt-left"), go(DriveInput::Back));
        assert_eq!(shortcut("alt-right"), go(DriveInput::Forward));
        for page in [
            "l",
            "r",
            "left",
            "ctrl-left",
            "ctrl-shift-r",
            "alt-shift-left",
            "ctrl-alt-l",
            "ctrl-a",
        ] {
            assert_eq!(shortcut(page), None, "{page}");
        }
    }

    #[test]
    fn an_address_shows_without_text_that_could_rearrange_the_bar() {
        assert_eq!(readable("about:blank"), "");
        assert_eq!(readable("http://a/\u{202e}gpj.exe\n"), "http://a/ gpj.exe ");
        assert_eq!(readable(&"a".repeat(5000)).len(), MAX_ADDRESS);
        assert_eq!(editable(&"a".repeat(5000)), "", "an edit of a part of it");
    }

    #[gpui::test]
    fn the_smallest_window_keeps_the_address_and_every_button(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE, TWO]);
        window.enter("two");
        let cx = window.cx;
        for percent in crate::INTERFACE_SIZES {
            cx.update(|_, cx| theme::set_interface_size(percent, cx));
            cx.simulate_resize(gpui::size(gpui::px(420.), gpui::px(260.)));
            cx.run_until_parked();
            let list = cx.debug_bounds("suggestions").unwrap();
            let rail = PageSidebar::width(true);
            assert!(list.left() >= rail, "{percent}: {list:?}");
            assert!(list.size.width >= theme::ui(200.), "{percent}: {list:?}");
            for part in ["toolbar-Back", "toolbar-Reload", "address", "page-area"] {
                let part = cx.debug_bounds(part).unwrap();
                assert!(part.right() <= gpui::px(420.), "{percent}: {part:?}");
                assert!(part.size.width >= gpui::px(20.), "{percent}: {part:?}");
            }
        }
        cx.update(|_, cx| theme::set_interface_size(100, cx));
    }
}
