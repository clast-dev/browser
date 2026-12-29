//! The start page of the window's own tabs: the sites that run on this
//! computer, as cards or as a list.

use std::path::Path;

use gpui::{AnyElement, Context, EventEmitter, SharedString, Window, div, prelude::*};
use gpui_component::{
    Selectable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
};

use super::theme;
use crate::{DevServers, TabRow};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Layout {
    Grid,
    List,
}

impl Layout {
    const FILE: &str = "shell-home-layout";

    fn load(dir: Option<&Path>) -> Self {
        match dir.and_then(|dir| std::fs::read_to_string(dir.join(Self::FILE)).ok()) {
            Some(value) if value.trim() == "list" => Self::List,
            _ => Self::Grid,
        }
    }

    pub fn save(self, dir: &Path) -> std::io::Result<()> {
        let value = match self {
            Self::Grid => "grid\n",
            Self::List => "list\n",
        };
        std::fs::write(dir.join(Self::FILE), value)
    }
}

/// What the person asked the view's window for.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum HomeEvent {
    /// Open the site at this address.
    Open(String),
    /// Keep the layout, unless it is the one already kept, and give the
    /// address field the keys back.
    Layout { layout: Layout, changed: bool },
}

#[derive(Debug, Clone, PartialEq)]
struct Site {
    title: String,
    url: String,
    up: bool,
    worktree: Option<String>,
}

/// What stands below the heading.
#[derive(Debug, Clone, PartialEq)]
enum Listing {
    Message(&'static str),
    Sites(Vec<Site>),
}

pub(crate) struct HomeView {
    layout: Layout,
    listing: Listing,
    /// The text the listing was last filtered by.
    query: String,
    /// The address of the site the arrow keys chose.
    selected: Option<String>,
    /// The window can open a site.
    acts: bool,
}

impl EventEmitter<HomeEvent> for HomeView {}

impl HomeView {
    /// `dir` is where the layout is kept.
    pub fn new(dir: Option<&Path>) -> Self {
        Self {
            layout: Layout::load(dir),
            listing: Listing::Message(LOOKING),
            query: String::new(),
            selected: None,
            acts: false,
        }
    }

    /// Shows the servers that match `query`, the text in the address field.
    /// Another text starts over without a chosen site. `title` names the open
    /// page at an address.
    pub fn show<'a>(
        &mut self,
        servers: &DevServers,
        title: impl Fn(&str) -> Option<&'a str>,
        query: &str,
        acts: bool,
        cx: &mut Context<Self>,
    ) {
        if self.query != query {
            self.query = query.to_owned();
            self.clear_selected(cx);
        }
        let listing = listing(servers, title, query);
        if (&self.listing, self.acts) != (&listing, acts) {
            self.listing = listing;
            self.acts = acts;
            cx.notify();
        }
    }

    /// The same for a window that hears of the servers only once the person
    /// opened a tab.
    pub fn wait_for_tab(&mut self, cx: &mut Context<Self>) {
        self.clear_selected(cx);
        if self.listing != Listing::Message(AFTER_A_TAB) {
            self.listing = Listing::Message(AFTER_A_TAB);
            self.acts = false;
            cx.notify();
        }
    }

    /// What stands in place of the sites.
    #[cfg(test)]
    pub fn message(&self) -> Option<&'static str> {
        match self.listing {
            Listing::Message(message) => Some(message),
            Listing::Sites(_) => None,
        }
    }

    pub fn layout(&self) -> Layout {
        self.layout
    }

    pub fn selected(&self) -> Option<&str> {
        self.selected.as_deref()
    }

    pub fn clear_selected(&mut self, cx: &mut Context<Self>) {
        if self.selected.take().is_some() {
            cx.notify();
        }
    }

    /// Whether a running site at `url` is shown.
    pub fn opens(&self, url: &str) -> bool {
        self.running().any(|site| site.url == url)
    }

    /// Selects the next or the previous running site; `false` without one.
    pub fn step(&mut self, down: bool, cx: &mut Context<Self>) -> bool {
        let urls: Vec<_> = self.running().map(|site| site.url.clone()).collect();
        let Some(last) = urls.len().checked_sub(1) else {
            return false;
        };
        let at = urls
            .iter()
            .position(|url| Some(url) == self.selected.as_ref());
        let next = if down {
            at.map_or(0, |at| (at + 1).min(last))
        } else {
            at.map_or(last, |at| at.saturating_sub(1))
        };
        self.selected = Some(urls[next].clone());
        cx.notify();
        true
    }

    pub fn choose(&mut self, layout: Layout, cx: &mut Context<Self>) {
        let changed = std::mem::replace(&mut self.layout, layout) != layout;
        cx.emit(HomeEvent::Layout { layout, changed });
        cx.notify();
    }

    fn running(&self) -> impl Iterator<Item = &Site> {
        let sites = match &self.listing {
            Listing::Sites(sites) => sites.as_slice(),
            Listing::Message(_) => &[],
        };
        sites.iter().filter(|site| site.up)
    }

    fn heading(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let option = |layout, label: &'static str| {
            Button::new(label)
                .small()
                .ghost()
                .tab_stop(true)
                .selected(self.layout == layout)
                .label(label)
                .on_click(cx.listener(move |view, _, _, cx| view.choose(layout, cx)))
        };
        div()
            .flex()
            .items_center()
            .gap_1()
            .child(
                div()
                    .flex_1()
                    .truncate()
                    .text_lg()
                    .child("Local dev servers"),
            )
            .child(option(Layout::Grid, "Grid"))
            .child(option(Layout::List, "List"))
    }

    fn sites(&self, sites: &[Site], cx: &mut Context<Self>) -> AnyElement {
        let list = self.layout == Layout::List;
        let worktree_column = list && sites.iter().any(|site| site.worktree.is_some());
        div()
            .flex()
            .when(list, |rows| rows.flex_col().gap_1())
            .when(!list, |rows| rows.flex_wrap().gap_3())
            .children(sites.iter().enumerate().map(|(i, site)| {
                let active = Some(&site.url) == self.selected.as_ref();
                let url = site.url.clone();
                div()
                    .id(("local-site", i))
                    .max_w_full()
                    .flex()
                    .flex_none()
                    .when(list, |row| row.w_full().items_center().px_3().py_1())
                    .when(!list, |card| card.w(theme::ui(250.)).flex_col().p_3())
                    .gap_2()
                    .rounded(theme::RADIUS_MD)
                    .border_1()
                    .border_color(if active { theme::INFO } else { theme::LINE })
                    .bg(if active {
                        theme::SURFACE_2
                    } else {
                        theme::SURFACE
                    })
                    .child(
                        div()
                            .when(list, |title| title.flex_1())
                            .truncate()
                            .child(SharedString::from(site.title.clone())),
                    )
                    .child(
                        div()
                            .when(list, |url| url.flex_1())
                            .debug_selector(move || format!("home-url-{i}"))
                            .truncate()
                            .text_size(theme::ui(theme::TEXT_SM))
                            .text_color(theme::FG_2)
                            .child(SharedString::from(site.url.clone())),
                    )
                    .when(worktree_column || site.worktree.is_some(), |card| {
                        card.child(
                            div()
                                .when(list, |path| path.flex_1())
                                .truncate()
                                .text_size(theme::ui(theme::TEXT_XS))
                                .text_color(theme::FG_3)
                                .children(
                                    site.worktree
                                        .as_ref()
                                        .map(|path| format!("Reported worktree: {path}")),
                                ),
                        )
                    })
                    .child(
                        div()
                            .flex_none()
                            .when(list, |status| status.w(theme::ui(64.)).text_right())
                            .text_size(theme::ui(theme::TEXT_XS))
                            .text_color(if site.up {
                                theme::POSITIVE
                            } else {
                                theme::FG_3
                            })
                            .child(if site.up { "Available" } else { "Offline" }),
                    )
                    .when(site.up && self.acts, |card| {
                        card.cursor_pointer()
                            .hover(|card| card.bg(theme::SURFACE_2))
                            .on_click(cx.listener(move |_, _, _, cx| {
                                cx.emit(HomeEvent::Open(url.clone()));
                            }))
                    })
            }))
            .into_any_element()
    }
}

impl Render for HomeView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let below = match &self.listing {
            Listing::Message(message) => message.into_any_element(),
            Listing::Sites(sites) => self.sites(sites, cx),
        };
        div()
            .id("home")
            .size_full()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .p_5()
            .gap_4()
            .child(self.heading(cx))
            .child(below)
    }
}

/// The title of the page that a tab of `tabs` shows at `url`. `failed` tells
/// which tabs did not load.
pub(crate) fn page_title<'a>(
    tabs: &'a [TabRow],
    failed: impl Fn(&TabRow) -> bool,
    url: &str,
) -> Option<&'a str> {
    let url = url.trim_end_matches('/');
    let tab = tabs.iter().find(|tab| {
        !tab.loading
            && !failed(tab)
            && tab.url.trim_end_matches('/') == url
            && !tab.title.trim().is_empty()
    });
    tab.map(|tab| tab.title.as_str())
}

const LOOKING: &str = "Looking for local dev servers…";
const AFTER_A_TAB: &str = "Local dev servers show here once you open a tab.";

fn listing<'a>(
    servers: &DevServers,
    title: impl Fn(&str) -> Option<&'a str>,
    query: &str,
) -> Listing {
    let projects = match servers {
        DevServers::Loading => return Listing::Message(LOOKING),
        DevServers::Unavailable => {
            return Listing::Message("Local dev servers are unavailable.");
        }
        DevServers::Available(projects) if projects.is_empty() => {
            return Listing::Message("No local dev servers found.");
        }
        DevServers::Available(projects) => projects,
    };
    let query = query.trim().to_lowercase();
    let mut sites = Vec::new();
    for project in projects {
        for server in &project.servers {
            let title = title(&server.url).unwrap_or(&server.label);
            let name = project.project.as_deref().unwrap_or_default();
            if [title, &server.label, &server.url, name]
                .iter()
                .any(|text| text.to_lowercase().contains(&query))
            {
                sites.push(Site {
                    title: title.to_owned(),
                    url: server.url.clone(),
                    up: server.up,
                    worktree: server.reported_worktree.clone(),
                });
            }
        }
    }
    if sites.is_empty() {
        return Listing::Message("No matching local sites.");
    }
    Listing::Sites(sites)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use clast_browser_sdk::{DevServer, DevServerProject};
    use gpui::{Entity, Modifiers, TestAppContext, VisualTestContext};

    use super::*;

    fn servers() -> DevServers {
        let server = |port: u16, up| DevServer {
            label: format!("Site {port}"),
            url: format!("http://localhost:{port}/"),
            up,
            reported_worktree: None,
        };
        DevServers::Available(vec![
            DevServerProject {
                project: Some("Orchard".into()),
                servers: vec![server(3000, false), server(3001, true)],
            },
            DevServerProject {
                project: None,
                servers: vec![server(3002, true)],
            },
        ])
    }

    type Asked = Rc<RefCell<Vec<HomeEvent>>>;

    fn home(cx: &mut TestAppContext) -> (Entity<HomeView>, Asked, &mut VisualTestContext) {
        cx.update(crate::ui::init);
        let (view, cx) = cx.add_window_view(|_, cx| {
            let mut view = HomeView::new(None);
            view.show(&servers(), |_| None, "", true, cx);
            view
        });
        let asked = Asked::default();
        let events = asked.clone();
        cx.update(|_, cx| {
            cx.subscribe(&view, move |_, event, _| {
                events.borrow_mut().push(event.clone())
            })
            .detach();
        });
        cx.run_until_parked();
        (view, asked, cx)
    }

    #[test]
    fn home_layout_survives_relaunch_and_defaults_to_grid() {
        let dir = tempfile::tempdir().unwrap();
        let read = || Layout::load(Some(dir.path()));
        assert_eq!(read(), Layout::Grid);
        Layout::List.save(dir.path()).unwrap();
        assert_eq!(read(), Layout::List);
        Layout::Grid.save(dir.path()).unwrap();
        assert_eq!(read(), Layout::Grid);
        std::fs::write(dir.path().join(Layout::FILE), "unknown").unwrap();
        assert_eq!(read(), Layout::Grid);
    }

    #[test]
    fn the_listing_says_why_it_shows_no_site() {
        let message = |servers: &DevServers, query| match listing(servers, |_| None, query) {
            Listing::Message(message) => message,
            Listing::Sites(sites) => panic!("{sites:?}"),
        };
        assert_eq!(message(&DevServers::Loading, ""), LOOKING);
        assert_eq!(
            message(&DevServers::Unavailable, ""),
            "Local dev servers are unavailable."
        );
        assert_eq!(
            message(&DevServers::Available(Vec::new()), "x"),
            "No local dev servers found."
        );
        assert_eq!(message(&servers(), "pear"), "No matching local sites.");
    }

    #[test]
    fn a_query_matches_the_page_title_the_label_the_address_and_the_project() {
        let urls = |query| match listing(
            &servers(),
            |url| url.contains("3002").then_some("Atlas"),
            query,
        ) {
            Listing::Sites(sites) => sites.into_iter().map(|site| site.url).collect(),
            Listing::Message(message) => vec![message.to_owned()],
        };
        assert_eq!(urls(" ATLAS "), ["http://localhost:3002/"]);
        assert_eq!(urls("site 3002"), ["http://localhost:3002/"]);
        assert_eq!(urls(":3001"), ["http://localhost:3001/"]);
        assert_eq!(
            urls("orchard"),
            ["http://localhost:3000/", "http://localhost:3001/"]
        );
    }

    #[gpui::test]
    fn the_arrows_stay_on_running_sites_and_end_at_the_last(cx: &mut TestAppContext) {
        let (view, _, cx) = home(cx);
        let mut step = |down| {
            view.update(cx, |view, cx| {
                assert!(view.step(down, cx));
                view.selected().unwrap().to_owned()
            })
        };
        assert_eq!(step(false), "http://localhost:3002/");
        assert_eq!(step(false), "http://localhost:3001/");
        assert_eq!(step(false), "http://localhost:3001/");
        assert_eq!(step(true), "http://localhost:3002/");
        assert_eq!(step(true), "http://localhost:3002/");
        view.update(cx, |view, cx| {
            view.show(&DevServers::Unavailable, |_| None, "", true, cx);
            assert!(!view.step(true, cx));
        });
    }

    #[gpui::test]
    fn another_text_drops_the_chosen_site(cx: &mut TestAppContext) {
        let (view, _, cx) = home(cx);
        view.update(cx, |view, cx| {
            assert!(view.step(true, cx));
            view.show(&servers(), |_| None, "", true, cx);
            assert!(view.selected().is_some(), "the same text");
            view.show(&servers(), |_| None, "3001", true, cx);
            assert_eq!(view.selected(), None);
        });
    }

    #[test]
    fn a_site_is_named_after_the_page_a_tab_shows_there() {
        let mut tab = TabRow::new(clast_browser_sdk::Tab("t1".into()));
        tab.url = "http://localhost:3001/".into();
        tab.title = "Atlas".into();
        let title = |tab: &TabRow, failed: bool| {
            let tabs = std::slice::from_ref(tab);
            page_title(tabs, |_| failed, "http://localhost:3001").map(str::to_owned)
        };
        assert_eq!(title(&tab, false).as_deref(), Some("Atlas"));
        assert_eq!(title(&tab, true), None);
        tab.loading = true;
        assert_eq!(title(&tab, false), None);
    }

    #[gpui::test]
    fn a_click_opens_only_a_running_site_and_only_when_the_window_can(cx: &mut TestAppContext) {
        let (view, asked, cx) = home(cx);
        let click = |cx: &mut VisualTestContext, at: &'static str| {
            let at = cx.debug_bounds(at).unwrap().center();
            cx.simulate_click(at, Modifiers::none());
        };
        click(cx, "home-url-0");
        assert_eq!(*asked.borrow(), []);
        click(cx, "home-url-1");
        let open = [HomeEvent::Open("http://localhost:3001/".into())];
        assert_eq!(*asked.borrow(), open);
        view.update(cx, |view, cx| {
            view.show(&servers(), |_| None, "", false, cx);
        });
        cx.run_until_parked();
        click(cx, "home-url-1");
        assert_eq!(*asked.borrow(), open);
    }
}
