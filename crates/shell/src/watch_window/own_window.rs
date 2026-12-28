//! The window's own tabs: the shared tab list, address bar and start page
//! around one page of the person's own.

use std::cell::Cell;
use std::rc::Rc;

use clast_browser_sdk::{DriveInput, Endpoint, Tab};
use gpui::{
    AnyElement, Context, Entity, FocusHandle, KeyDownEvent, Modifiers, MouseButton,
    NavigationDirection, Pixels, ScrollHandle, SharedString, Size, Subscription, SvgRenderer,
    Window, canvas, deferred, div, prelude::*,
};
use gpui_component::{
    Disableable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
};
use gpui_kit_assets::IconName;

use super::address::{self, Shortcut};
use super::files::Files;
use super::home::HomeWindow;
use super::own::{self, OwnTabs};
use super::settings::{Back, SettingsWindow};
use super::strip;
use super::{Link, WatchWindow, content_size, hint, replace_view, suggestions};
use crate::address_prefix::Prefix;
use crate::history::{self, Change};
use crate::search::{search_engine, search_url, submission_url};
use crate::sessions::{clean, cut};
use crate::settings_search::{self, Entry};
use crate::suggest::{self, Remote, Suggestion};
use crate::ui::address::{
    AddressEvent, AddressFacts, AddressView, Destination, SuggestionFacts, SuggestionUpdate,
};
use crate::ui::home::{HomeEvent, HomeView, page_title};
use crate::ui::tabs::{TabAction, TabItem, TabsEvent, TabsFacts, TabsView};
use crate::ui::theme;
use crate::{TabCommand, TabRow};

const SIDEBAR: f32 = 200.;
/// The sidebar of a window narrower than [`NARROW_BELOW`].
const RAIL: f32 = 52.;
const NARROW_BELOW: f32 = 640.;
const TOOLBAR: f32 = 44.;
const BUTTON: f32 = 28.;
/// Longer page titles are cut in the window's title.
const MAX_TITLE: usize = 80;
const GAP: f32 = 4.;
/// A toolbar narrower than this has the word beside the address left out, and
/// the suggestions under its buttons too.
const SHORT_BELOW: f32 = 480.;

/// Whether the shown tab leaves the start page.
#[derive(Clone, Copy, PartialEq)]
enum Leaving {
    No,
    /// The page was sent somewhere, and its browser has yet to say so.
    Asked,
    /// It loads. When that ends with the tab still blank, as after a download,
    /// it stayed.
    Loading,
}

pub(super) struct OwnWindow {
    focus: FocusHandle,
    endpoint: Endpoint,
    tasks: tokio::runtime::Handle,
    svg: SvgRenderer,
    own: Entity<OwnTabs>,
    tabs: Entity<TabsView>,
    address: Entity<AddressView>,
    home: Entity<HomeView>,
    files: Entity<Files>,
    /// The tab on show, and its page once it has one to show.
    shown: Option<Tab>,
    page: Option<Entity<WatchWindow>>,
    /// A tab the person asked for is on its way. The start page shows for it
    /// already.
    expecting: bool,
    leaving: Leaving,
    /// Whether the start page was on show at the last change.
    at_home: bool,
    /// Why what the person entered went nowhere.
    error: Option<SharedString>,
    /// The text that error is about.
    refused: SharedString,
    /// The size of the page area as last drawn.
    area: Rc<Cell<Size<Pixels>>>,
    suggestions: ScrollHandle,
    _subscriptions: Vec<Subscription>,
}

impl OwnWindow {
    /// With `new_tab` it opens one, else it shows the tab shown last.
    pub fn new(
        endpoint: Endpoint,
        tasks: tokio::runtime::Handle,
        svg: SvgRenderer,
        new_tab: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        window.set_window_title("Clast Browser");
        let view = cx.weak_entity();
        window.on_window_should_close(cx, move |window, cx| {
            view.update(cx, |view, cx| view.leave_page(window, cx)).ok();
            true
        });
        let own = own::own_tabs(&endpoint, &tasks, cx);
        let tabs = cx.new(|_| {
            TabsView::new(Some(|text, _, window, cx| {
                hint(text.to_owned().into(), window, cx)
            }))
            .with_hints("New tab (Ctrl+T)", "Close tab (Ctrl+W)")
            .with_one_engine()
        });
        let address = cx.new(|cx| {
            let hint = |text: &str, window: &mut Window, cx: &mut gpui::App| {
                hint(text.to_owned().into(), window, cx)
            };
            let mut view = AddressView::new(Some(hint), window, cx);
            view.offer_only(offered);
            view
        });
        let dir = endpoint.state_dir.clone();
        let home = cx.new(|_| HomeView::new(dir.as_deref()));
        let files = own.read(cx).files().clone();
        cx.on_release(|view, cx| view.files.update(cx, |files, _| files.leave()))
            .detach();
        let subscriptions = vec![
            cx.observe_in(&own, window, |view, _, window, cx| view.sync(window, cx)),
            cx.subscribe_in(&tabs, window, Self::tabs_event),
            cx.subscribe_in(&address, window, |view, _, event, window, cx| match event {
                AddressEvent::Changed => view.suggest(window, cx),
                AddressEvent::Submit => view.submit(window, cx),
                AddressEvent::Dismissed => cx.notify(),
            }),
            cx.observe(&address, |_, _, cx| cx.notify()),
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
                    view.focus_address(false, window, cx);
                }
            }),
            cx.observe(&files, |_, _, cx| cx.notify()),
            cx.subscribe_in(&files, window, |view, _, _, window, cx| {
                view.focus_page(window, cx);
            }),
            Self::intercept_keys(window, cx),
        ];
        let mut view = Self {
            focus: cx.focus_handle(),
            endpoint,
            tasks,
            svg,
            own,
            tabs,
            address,
            home,
            files,
            shown: None,
            page: None,
            expecting: false,
            leaving: Leaving::No,
            at_home: true,
            error: None,
            refused: SharedString::default(),
            area: Rc::default(),
            suggestions: ScrollHandle::new(),
            _subscriptions: subscriptions,
        };
        view.focus.focus(window, cx);
        view.expecting = view.own.update(cx, |own, cx| {
            // A tab that an earlier window asked for may have come meanwhile.
            let expecting = own.is_awaited(new_tab, cx);
            own.start(cx);
            own.discover(cx);
            expecting
        });
        if let Some(url) = view.own.read(cx).first_address.clone() {
            view.address.update(cx, |address, cx| {
                address.sync(&url, true, true, window, cx);
            });
        }
        // The page needs the size of its area, which the first drawing tells.
        cx.defer_in(window, |view, window, cx| {
            // News of the tabs can have brought a page already.
            if view.page.is_none() {
                view.focus_address(false, window, cx);
            }
            view.sync(window, cx);
        });
        if new_tab {
            view.open_tab(None, window, cx);
        }
        view
    }

    /// The start page shows for a blank tab, and without one.
    fn shows_home(&self, cx: &gpui::App) -> bool {
        self.expecting
            || self.shown.is_none()
            || self.own.read(cx).starts_blank() && self.leaving == Leaving::No
    }

    /// Follows the tabs as the service has them now.
    fn sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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
                self.tabs.read(cx).scroll_to_item(at);
            }
        }
        let back = (self.shown.clone().filter(|_| switched && !self.expecting))
            .and_then(|tab| self.own.update(cx, |own, _| own.take_back(&tab)));
        if let Some((url, going)) = &back {
            self.address.update(cx, |view, cx| {
                view.sync(url, true, true, window, cx);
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
        first = first.or(back.and_then(|(url, going)| (!going).then_some(url)));
        self.sync_title(row.as_ref(), window);
        let url = row.as_ref().map_or("", |row| match row.url.as_str() {
            "about:blank" => "",
            url => url,
        });
        if failed && self.shown.is_none() {
            // The address went nowhere, so it is the person's to send again.
            self.address.update(cx, |view, _| view.submitted(""));
            self.focus_address(false, window, cx);
        } else if first.is_none() && self.leaving == Leaving::No && !self.expecting {
            // What the person typed for the new tab meanwhile stays.
            let replaces = switched && arrival.is_none();
            self.address.update(cx, |view, cx| {
                view.sync(url, replaces, true, window, cx);
            });
        }
        if let Some(url) = first {
            self.send_page(DriveInput::Navigate { url }, window, cx);
            // The person may be at the next address already.
            if !self.address.read(cx).is_edited(cx) {
                self.focus_page(window, cx);
            }
        } else if !self.shows_home(cx) && (self.page.is_none() || self.at_home) {
            if self.page.is_none() {
                self.show_page(None, window, cx);
            }
            // The page came after the start page or a blank one, while nobody typed.
            let address = self.address.read(cx);
            let waits = failed || !switched && address.has_focus(window, cx);
            if waits && !address.is_edited(cx) {
                self.focus_page(window, cx);
            }
        }
        if switched && arrival.is_none() && !self.expecting {
            self.focus_page(window, cx);
        } else if self.shows_home(cx) && self.page_has_keys(window, cx) {
            // Back at the start page, which covers the tab's page.
            self.focus_address(false, window, cx);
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

    fn sync_home(&self, cx: &mut Context<Self>) {
        let own = self.own.read(cx);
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
            if let Some((url, driver)) = unsent {
                self.own.update(cx, |own, _| match own.is_closing(&tab) {
                    true => driver.iter().for_each(|driver| driver.abort()),
                    false => own.send_off(tab, url, driver),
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
        let link = Link {
            home: workspace.endpoint.clone(),
            server: None,
            session: workspace.id.clone(),
            created_ms: None,
            own: Some(own::Unsent::default()),
            tasks: self.tasks.clone(),
            svg: self.svg.clone(),
        };
        let load = load.or_else(|| {
            let (url, going) = self.own.update(cx, |own, _| own.take_back(&tab))?;
            (!going).then_some(DriveInput::Navigate { url })
        });
        let area = self.area.get();
        let page = cx.new(|cx| WatchWindow::own(link, tab, area, load, window, cx));
        cx.observe(&page, |_, _, cx| cx.notify()).detach();
        self.page = Some(page);
    }

    /// Sends the shown tab somewhere, and gives its page the keys.
    fn go(&mut self, input: DriveInput, window: &mut Window, cx: &mut Context<Self>) {
        self.send_page(input, window, cx);
        self.focus_page(window, cx);
        self.at_home = self.shows_home(cx);
        cx.notify();
    }

    /// A page whose watch ended starts again.
    fn send_page(&mut self, input: DriveInput, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(tab) = &self.shown {
            self.own.update(cx, |own, _| own.end_departure(tab));
        }
        self.leaving = match &input {
            DriveInput::Navigate { url } if url != "about:blank" => Leaving::Asked,
            _ => Leaving::No,
        };
        let running = self
            .page
            .clone()
            .filter(|page| page.read(cx).ended.is_none());
        match running {
            Some(page) => page.update(cx, |page, cx| page.load_own(input, cx)),
            None => self.show_page(Some(input), window, cx),
        }
    }

    /// Gives the page the keys, or the address while the start page shows.
    fn focus_page(&self, window: &mut Window, cx: &mut Context<Self>) {
        match &self.page {
            _ if self.shows_home(cx) => self.focus_address(false, window, cx),
            Some(page) => page.read(cx).focus.clone().focus(window, cx),
            None => self.focus.focus(window, cx),
        }
    }

    fn page_has_keys(&self, window: &Window, cx: &gpui::App) -> bool {
        let page = self.page.as_ref();
        page.is_some_and(|page| page.read(cx).focus.is_focused(window))
    }

    fn focus_address(&self, select: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.address
            .update(cx, |view, cx| view.focus(select, window, cx));
    }

    /// Puts the shown tab's address back after text that did not go to it.
    fn restore_address(&self, window: &mut Window, cx: &mut Context<Self>) {
        let own = self.own.read(cx);
        let url = own.frame().active().map(|row| row.url.clone());
        let url = url.filter(|url| url != "about:blank").unwrap_or_default();
        self.address.update(cx, |view, cx| {
            view.sync(&url, true, true, window, cx);
        });
    }

    /// Opens a tab that goes to `address`, or to the start page. One is on its
    /// way at a time, and an address meanwhile is for that one.
    fn open_tab(&mut self, address: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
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
        if self.shown.as_ref() == Some(tab) {
            self.focus_page(window, cx);
            return;
        }
        let select = TabCommand::Select(tab.clone());
        self.own.update(cx, |own, cx| own.control(select, cx));
    }

    fn select_neighbor(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let rows = self.own.read(cx).frame().tabs();
        let at = rows
            .iter()
            .position(|row| Some(&row.tab) == self.shown.as_ref());
        let next = match (at, rows.len()) {
            (Some(at), len) if forward => (at + 1) % len,
            (Some(at), len) => (at + len - 1) % len,
            (None, _) => return,
        };
        let tab = rows[next].tab.clone();
        self.select(&tab, window, cx);
    }

    fn tabs_event(
        &mut self,
        _: &Entity<TabsView>,
        event: &TabsEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            TabsEvent::NewTab => self.open_tab(None, window, cx),
            TabsEvent::Tab(target, TabAction::Select) => self.select(&target.tab, window, cx),
            TabsEvent::Tab(target, TabAction::Close(_)) => self.close_tab(&target.tab, window, cx),
            // There is one engine, and nothing in a menu yet.
            TabsEvent::EngineMenu(_) | TabsEvent::Tab(_, TabAction::Menu(_)) => {}
        }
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
        if self.shown.is_some() && !self.expecting {
            self.go(DriveInput::Navigate { url }, window, cx);
        } else {
            self.open_tab(Some(url), window, cx);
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
                self.show_settings(hit, window, cx);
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
                self.open_tab(url, window, cx);
            }
            Prefix::WebKit => return Err("Only the Mac app has WebKit tabs.".into()),
        }
        Ok(())
    }

    /// Goes where a suggestion leads, if the list still has it.
    fn pick(&mut self, suggestion: &Suggestion, window: &mut Window, cx: &mut Context<Self>) {
        let view = self.address.read(cx);
        if !view.contains(suggestion, cx) {
            return;
        }
        let text = view.text(cx);
        self.address.update(cx, |view, cx| view.dismiss(cx));
        match suggestion {
            Suggestion::Tab { tab, .. } => {
                self.restore_address(window, cx);
                self.select(tab, window, cx);
            }
            Suggestion::History { url, .. } | Suggestion::Search { url, .. } => {
                self.open_address(url.clone(), &text, window, cx);
            }
            Suggestion::Setting { entry, .. } => self.show_settings(Some(entry), window, cx),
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
        let own = self.own.clone();
        self.address.update(cx, |view, cx| {
            let frame = own.read(cx).frame().clone();
            let facts = suggestion_facts(&frame, dir.as_deref());
            view.show_edit(facts, history, remote_task, remote, cx);
        });
    }

    fn refresh_suggestions(&self, update: SuggestionUpdate, cx: &mut Context<Self>) {
        if self.address.read(cx).has_edit() {
            let frame = self.own.read(cx).frame().clone();
            let dir = self.endpoint.state_dir.clone();
            self.address.update(cx, |view, cx| {
                view.refresh(suggestion_facts(&frame, dir.as_deref()), update, cx);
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

    /// The window's shortcuts, which neither the page nor a field gets.
    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let stroke = &event.keystroke;
        let control = stroke.modifiers == Modifiers::control();
        let forward = strip::shortcut(stroke);
        let address = address::shortcut(stroke);
        let named = control && matches!(stroke.key.as_str(), "t" | "w" | ",");
        if !named && forward.is_none() && address.is_none() {
            return;
        }
        cx.stop_propagation();
        // One press is one tab.
        if event.is_held {
            return;
        }
        match (stroke.key.as_str(), forward, address) {
            (_, Some(forward), _) => self.select_neighbor(forward, window, cx),
            (_, _, Some(Shortcut::EditAddress)) => self.focus_address(true, window, cx),
            (_, _, Some(Shortcut::Go(input))) => self.travel(input, window, cx),
            ("t", ..) => self.open_tab(None, window, cx),
            ("w", ..) => {
                // The tab behind the start page of a new one is not on show.
                if let Some(tab) = self.shown.clone().filter(|_| !self.expecting) {
                    self.close_tab(&tab, window, cx);
                }
            }
            _ => self.show_settings(None, window, cx),
        }
    }

    /// Goes that way, if the shown tab can.
    fn travel(&mut self, input: DriveInput, window: &mut Window, cx: &mut Context<Self>) {
        if self.can_go(&input, cx) {
            self.go(input, window, cx);
        }
    }

    /// Whether the shown tab has a page to go to that way.
    fn can_go(&self, input: &DriveInput, cx: &gpui::App) -> bool {
        let row = self.own.read(cx).frame().active();
        let Some(row) = row else { return false };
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

    fn show_sessions(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.leave_page(window, cx);
        let (endpoint, tasks) = (self.endpoint.clone(), self.tasks.clone());
        let svg = self.svg.clone();
        replace_view(window, cx, |window, cx| {
            HomeWindow::new(endpoint, tasks, svg, None, window, cx)
        });
    }

    fn show_settings(
        &mut self,
        entry: Option<&'static Entry>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A service reached without its files has no settings to change here.
        let Some(state_dir) = self.endpoint.state_dir.clone() else {
            return;
        };
        self.leave_page(window, cx);
        let (endpoint, tasks) = (self.endpoint.clone(), self.tasks.clone());
        let svg = self.svg.clone();
        replace_view(window, cx, |window, cx| {
            let back = Back::OwnTabs(entry);
            SettingsWindow::new(endpoint, state_dir, tasks, svg, back, window, cx)
        });
    }

    fn sidebar(&self, narrow: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let own = self.own.read(cx);
        let width = theme::ui(if narrow { RAIL } else { SIDEBAR });
        let facts = TabsFacts {
            rows: (own.frame().tabs().iter())
                .map(|row| {
                    let active = !self.expecting && self.shown.as_ref() == Some(&row.tab);
                    TabItem {
                        // The person has all of these, always.
                        held: false,
                        asks: self.files.read(cx).asks(&row.tab),
                        ..TabItem::of_window(row, None, false, active)
                    }
                })
                .collect(),
            width: width.into(),
            collapsed: narrow,
            can_act: !self.expecting,
            starting_chromium: self.expecting,
        };
        self.tabs.update(cx, |view, _| view.set_facts(facts));
        let sessions = Button::new("sessions")
            .ghost()
            .small()
            .w_full()
            .icon(IconName::Bot)
            .when(!narrow, |button| button.label("Agent sessions"))
            .accessibility_label("Agent sessions")
            .tooltip("Agent sessions")
            .on_click(cx.listener(|view, _, window, cx| view.show_sessions(window, cx)));
        let settings = Button::new("settings")
            .ghost()
            .small()
            .w_full()
            .icon(IconName::Settings)
            .when(!narrow, |button| button.label("Settings"))
            .accessibility_label("Settings")
            .tooltip("Settings (Ctrl+,)")
            .on_click(cx.listener(|view, _, window, cx| view.show_settings(None, window, cx)));
        div()
            .debug_selector(|| "sidebar".into())
            .flex_none()
            .w(width)
            .h_full()
            .flex()
            .flex_col()
            .border_r_1()
            .border_color(theme::LINE)
            .child(
                div()
                    .flex_none()
                    .h(theme::ui(TOOLBAR))
                    .px(theme::ui(6.))
                    .flex()
                    .items_center()
                    .child(sessions),
            )
            .child(self.tabs.clone())
            .when(self.endpoint.state_dir.is_some(), |sidebar| {
                sidebar.child(div().flex_none().p(theme::ui(6.)).child(settings))
            })
    }

    fn toolbar(&self, room: Pixels, cx: &mut Context<Self>) -> impl IntoElement {
        let own = self.own.read(cx);
        let row = own.frame().active();
        let loading = row.is_some_and(|row| row.loading);
        let failed = self.page.as_ref().is_some_and(|page| {
            let page = page.read(cx);
            page.ended.is_some() || page.address_bar.error().is_some()
        });
        let state = match self.shows_home(cx) {
            true => None,
            false if loading || self.leaving != Leaving::No => Some("Loading"),
            false if failed => Some("Failed"),
            false => Some("Loaded"),
        };
        let facts = AddressFacts {
            url: (row.filter(|_| !self.expecting))
                .map_or_else(SharedString::default, |row| row.url.clone().into()),
            watched: false,
            load_state: state,
            has_room: room >= theme::ui(SHORT_BELOW),
            enabled: true,
        };
        self.address.update(cx, |view, _| view.show(facts));
        let last = match loading {
            true => ("Stop", IconName::Square, DriveInput::Stop),
            false => ("Reload", IconName::RefreshCw, DriveInput::Reload),
        };
        let buttons = [
            ("Back", IconName::ArrowLeft, DriveInput::Back),
            ("Forward", IconName::ArrowRight, DriveInput::Forward),
            last,
        ]
        .map(|(label, icon, input)| {
            let button = Button::new(label)
                .ghost()
                .icon(icon)
                .size(theme::ui(BUTTON))
                .accessibility_label(label)
                .tooltip(label)
                .disabled(!self.can_go(&input, cx))
                .on_click(cx.listener(move |view, _, window, cx| {
                    view.go(input.clone(), window, cx);
                }));
            div()
                .flex_none()
                .debug_selector(move || format!("toolbar-{label}"))
                .child(button)
        });
        div()
            .flex_none()
            .h(theme::ui(TOOLBAR))
            .px(theme::ui(10.))
            .flex()
            .items_center()
            .gap(theme::ui(GAP))
            .border_b_1()
            .border_color(theme::LINE)
            .children(buttons)
            .child(
                div()
                    .debug_selector(|| "address".into())
                    .relative()
                    .flex_1()
                    .min_w_0()
                    .child(self.address.clone())
                    .children(self.suggestion_list(room < theme::ui(SHORT_BELOW), cx)),
            )
    }

    fn suggestion_list(&self, short: bool, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (rows, selected) = self.address.read(cx).rows();
        if rows.is_empty() {
            return None;
        }
        let this = cx.weak_entity();
        let pick = Rc::new(
            move |row: &Suggestion, window: &mut Window, cx: &mut gpui::App| {
                this.update(cx, |view, cx| view.pick(row, window, cx)).ok();
            },
        );
        let room = (self.area.get().height - theme::ui(8.)).max(theme::ui(48.));
        let list = suggestions::list(rows, selected, room, &self.suggestions, pick);
        let list = div()
            .absolute()
            .top(theme::ui(36.))
            .left(match short {
                true => -theme::ui((BUTTON + GAP) * 3.),
                false => gpui::px(0.),
            })
            .right_0()
            .child(list);
        Some(deferred(list).with_priority(1).into_any_element())
    }

    /// Why something did not work, with a button that takes it away.
    fn notice(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let own = self.own.read(cx);
        let exit = own.frame().browser_exit_message();
        let why = (self.error.clone())
            .or_else(|| own.error().map(|why| why.to_owned().into()))
            .or_else(|| exit.map(Into::into))?;
        let closes = self.error.is_some() || own.error().is_some();
        let close = Button::new("close-notice")
            .ghost()
            .xsmall()
            .icon(IconName::Close)
            .accessibility_label("Close message")
            .on_click(cx.listener(|view, _, _, cx| {
                view.error = None;
                view.own.update(cx, |own, cx| own.clear_error(cx));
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

fn suggestion_facts<'a>(
    frame: &'a crate::Frame,
    dir: Option<&'a std::path::Path>,
) -> SuggestionFacts<'a> {
    SuggestionFacts {
        tabs: frame.tabs(),
        active: frame.active().map(|row| &row.tab),
        preferences: dir,
    }
}

impl Render for OwnWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let width = content_size(window).width;
        let narrow = width < theme::ui(NARROW_BELOW);
        let sidebar = theme::ui(if narrow { RAIL } else { SIDEBAR });
        let area = self.area.clone();
        let measured = canvas(move |bounds, _, _| area.set(bounds.size), |_, (), _, _| {});
        let below = match (self.shows_home(cx), &self.page) {
            (true, _) => Some(self.home.clone().into_any_element()),
            (false, page) => page.clone().map(IntoElement::into_any_element),
        };
        div()
            .size_full()
            .flex()
            .bg(theme::BG)
            .text_color(theme::FG)
            .text_size(theme::ui(theme::TEXT_SM))
            .track_focus(&self.focus)
            .capture_key_down(cx.listener(Self::key_down))
            .on_mouse_down(
                MouseButton::Navigate(NavigationDirection::Back),
                cx.listener(|view, _, window, cx| view.travel(DriveInput::Back, window, cx)),
            )
            .on_mouse_down(
                MouseButton::Navigate(NavigationDirection::Forward),
                cx.listener(|view, _, window, cx| view.travel(DriveInput::Forward, window, cx)),
            )
            .child(self.sidebar(narrow, cx))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .flex()
                    .flex_col()
                    .child(self.toolbar(width - sidebar, cx))
                    .children(self.notice(cx))
                    .child(
                        div()
                            .debug_selector(|| "own-page".into())
                            .relative()
                            .flex_1()
                            .min_h_0()
                            .child(measured.absolute().inset_0())
                            .children(below)
                            .child(self.files.clone()),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use clast_browser_kit::tab_control::Command;
    use clast_browser_kit::tabs::Load;
    use clast_browser_sdk::{AppAnswer, AppWant, Event};
    use gpui::{EntityInputHandler as _, TestAppContext, VisualTestContext, point};
    use gpui_component::Root;
    use tokio::sync::mpsc;

    use super::super::files::News;
    use super::super::own::tests::Asked;
    use super::super::shown;
    use super::*;
    use crate::Frame;
    use crate::search_engines::{self, Fields};

    struct Opened<'a> {
        view: Entity<OwnWindow>,
        asked: Asked,
        state: tempfile::TempDir,
        cx: &'a mut VisualTestContext,
    }

    /// The window with `urls` open in tabs `t0`, `t1` and so on, the first one
    /// shown. No service answers.
    fn open<'a>(cx: &'a mut TestAppContext, urls: &[&str]) -> Opened<'a> {
        cx.update(crate::ui::init);
        let state = tempfile::tempdir().unwrap();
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
                OwnWindow::new(endpoint, tasks, svg, false, window, cx)
            });
            view = Some(own.clone());
            Root::new(own, window, cx)
        });
        // Dropping it here would end tasks of the window still open.
        std::mem::forget(runtime);
        let view = view.unwrap();
        cx.simulate_resize(gpui::size(gpui::px(960.), gpui::px(650.)));
        cx.run_until_parked();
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
        fn come_back(&mut self, meanwhile: impl FnOnce(&mut Self), new_tab: bool) {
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
                let view = cx.new(|cx| OwnWindow::new(endpoint, tasks, svg, new_tab, window, cx));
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
                page.read(cx).address_bar.loads()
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
            view.page.as_ref().unwrap().read(cx).address_bar.loads()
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
            own.send_off(Tab("t0".into()), TWO.into(), Some(driver));
        });
        window.change(|frame| assert!(frame.tabs.select(&Tab("t0".into()))));
        let departing = own.read_with(window.cx, |own, _| own.departing());
        assert_eq!((departing, window.loads()), (vec!["t0".into()], 0));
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
                own.send_off(Tab("t0".into()), ONE.into(), Some(driver));
            });
            window.change(|frame| assert!(frame.tabs.select(&Tab("t0".into()))));
            assert_eq!(window.shows_home(), !loading);
        }
    }

    #[gpui::test]
    fn a_window_that_opens_a_tab_leaves_the_one_before_on_its_way(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE]);
        window.enter(TWO);
        window.cx.simulate_keystrokes("enter");
        let leave = |window: &mut Opened| {
            (window.view).update_in(window.cx, |view, window, cx| view.leave_page(window, cx));
        };
        window.come_back(leave, true);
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
            view.page.as_ref().unwrap().read(cx).address_bar.loads()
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
            view.page.as_ref().unwrap().read(cx).address_bar.loads()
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
        window.come_back(|_| {}, false);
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
        window.come_back(|window| window.open_arrives("t1"), false);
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
        window.come_back(|window| window.open_arrives("t0"), true);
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
        window.come_back(stops, false);
        assert_eq!(window.address(), "");
        let own = window.view.read_with(window.cx, |view, _| view.own.clone());
        assert_eq!(
            own.read_with(window.cx, |own, _| own.first_address.clone()),
            None
        );
    }

    #[gpui::test]
    fn a_new_tab_opens_after_one_that_failed_out_of_sight(cx: &mut TestAppContext) {
        let mut window = open(cx, &[ONE]);
        window.enter("ch:two.test");
        window.cx.simulate_keystrokes("enter");
        window.asked.commands();
        let fails = |window: &mut Opened| window.answer(TabCommand::Open(None), Some("No room."));
        window.come_back(fails, true);
        assert_eq!(window.asked.commands(), [TabCommand::Open(None)]);
        window.open_arrives("t1");
        assert!(window.shows_home(), "the old address was for the other tab");

        window.cx.simulate_keystrokes("ctrl-t");
        window.come_back(fails, false);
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
            assert_eq!(window.asked.commands(), [asks], "{keys}");
        }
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
        let page = window.cx.debug_bounds("own-page").unwrap();
        for percent in crate::INTERFACE_SIZES {
            window
                .cx
                .update(|_, cx| theme::set_interface_size(percent, cx));
            for (width, height) in [(420., 260.), (960., 650.)] {
                let size = gpui::size(gpui::px(width), gpui::px(height));
                window.cx.simulate_resize(size);
                window.cx.run_until_parked();
                let area = window.cx.debug_bounds("own-page").unwrap();
                let card = window.cx.debug_bounds("file-card").unwrap();
                let save = window.cx.debug_bounds("file-save").unwrap();
                assert!(card.contains(&save.bottom_right()), "{percent}: {save:?}");
                assert!(area.contains(&card.origin), "{percent}: {card:?}");
                assert!(area.contains(&card.bottom_right()), "{percent}: {card:?}");
            }
        }
        window.cx.update(|_, cx| theme::set_interface_size(100, cx));
        window.cx.run_until_parked();
        assert_eq!(window.cx.debug_bounds("own-page"), Some(page));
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
            let settings = window.cx.update(|window, cx| {
                let root = window.root::<Root>().flatten().unwrap();
                shown::<SettingsWindow>(root.into(), cx).is_some()
            });
            assert_eq!(settings, text == "set:", "{text}");
        }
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
            assert!(list.left() >= theme::ui(RAIL), "{percent}: {list:?}");
            assert!(list.size.width >= theme::ui(200.), "{percent}: {list:?}");
            for part in ["toolbar-Back", "toolbar-Reload", "address", "own-page"] {
                let part = cx.debug_bounds(part).unwrap();
                assert!(part.right() <= gpui::px(420.), "{percent}: {part:?}");
                assert!(part.size.width >= gpui::px(20.), "{percent}: {part:?}");
            }
        }
        cx.update(|_, cx| theme::set_interface_size(100, cx));
    }
}
