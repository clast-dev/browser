use clast_browser_sdk::Tab;
use gpui::{
    Context, Div, Entity, MouseButton, Pixels, Point, SharedString, Stateful, Subscription, Window,
    div, prelude::*, px,
};
use gpui_component::{
    Disableable as _, Selectable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
};
use gpui_kit_assets::IconName;
use objc2::Message as _;
use objc2_foundation::NSPoint;
use tokio::sync::oneshot;

use super::control::Kind;
use super::page_slot::chrome_view;
use super::share::ShareCommand;
use super::sidebar_hint::{self, Place, hinted};
use super::{Shell, popup, theme};
use crate::ui::tabs::{
    HintPlace, ROW_HEIGHT, SECTION_HEIGHT, TabAction, TabItem, TabKind, TabTarget, TabsEvent,
    TabsFacts, TabsView, personal_tooltip, section_header, tab_label, tab_tooltip,
};
use crate::{Action, TabCommand, save_sidebar_collapsed, save_sidebar_width, usage_label};

pub(super) const SIDEBAR_WIDTH: f32 = 200.;
const MIN_WIDTH: f32 = 160.;
const MAX_WIDTH: f32 = 420.;
/// The width a wide sidebar leaves for the toolbar and the page.
const CONTENT_WIDTH: f32 = 400.;
/// The least it leaves them, even when that makes the sidebar narrow.
const LEAST_CONTENT_WIDTH: f32 = 360.;
/// The band at the sidebar's edge that resizes it.
const RESIZE_HANDLE: f32 = 6.;
pub(super) const RAIL_WIDTH: f32 = 52.;
/// The header's height, which also holds the traffic lights in the sidebar.
pub(super) const TOOLBAR_HEIGHT: f32 = 44.;
/// Where the traffic lights end, measured from the window's leading edge.
pub(super) const TRAFFIC_LIGHTS_END: f32 = 76.;
pub(super) const TOOLBAR_BUTTON: f32 = 28.;

pub(super) struct TabsUi {
    pub(super) view: Entity<TabsView>,
    _events: Subscription,
}

impl TabsUi {
    pub(super) fn new(window: &Window, cx: &mut Context<Shell>) -> Self {
        let view = cx.new(|_| {
            TabsView::new(Some(|text, place, window, cx| {
                let place = match place {
                    HintPlace::Sidebar(width) => Place::Sidebar(width),
                    HintPlace::Pointer => Place::Pointer,
                };
                sidebar_hint::build(text, None, place, window, cx)
            }))
        });
        let events = cx.subscribe_in(&view, window, Shell::tabs_event);
        Self {
            view,
            _events: events,
        }
    }
}

impl Shell {
    /// The sidebar's width on screen. The field and the saved width are for
    /// an interface size of 100% and a window with room for them.
    pub(super) fn sidebar_width(&self) -> f32 {
        let width = if self.sidebar_collapsed {
            RAIL_WIDTH
        } else {
            let limit = self.viewport.map_or(f32::INFINITY, |viewport| {
                let room = f32::from(viewport.width) / theme::scale();
                (room - CONTENT_WIDTH).max(MIN_WIDTH.min(room - LEAST_CONTENT_WIDTH))
            });
            self.sidebar_width.min(limit).max(RAIL_WIDTH)
        };
        width * theme::scale()
    }

    pub(super) fn resize_sidebar(&mut self, event: &gpui::MouseMoveEvent, cx: &mut Context<Self>) {
        let Some((start, width)) = self.sidebar_resize else {
            return;
        };
        // A release outside the window never reaches the shell.
        if event.pressed_button != Some(MouseButton::Left) {
            self.finish_sidebar_resize(cx);
            return;
        }
        let width = clamp_width(width + f32::from(event.position.x - start) / theme::scale());
        if width != self.sidebar_width {
            self.sidebar_width = width;
            cx.notify();
        }
    }

    pub(super) fn finish_sidebar_resize(&mut self, cx: &mut Context<Self>) {
        let Some((_, before)) = self.sidebar_resize.take() else {
            return;
        };
        if before != self.sidebar_width
            && let Some(dir) = &self.preferences
            && let Err(error) = save_sidebar_width(dir, self.sidebar_width)
        {
            self.error = Some(format!("Could not save the sidebar width: {error}"));
        }
        cx.notify();
    }

    /// Dragging this band resizes the expanded sidebar.
    fn resize_handle(&self, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("sidebar-resize")
            .absolute()
            .top_0()
            .bottom_0()
            .right(-theme::ui(RESIZE_HANDLE / 2.))
            .w(theme::ui(RESIZE_HANDLE))
            .cursor_col_resize()
            .when(self.sidebar_resize.is_some(), |handle| {
                handle.bg(theme::LINE)
            })
            .hover(|handle| handle.bg(theme::LINE))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|shell, event: &gpui::MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    shell.sidebar_resize =
                        Some((event.position.x, shell.sidebar_width() / theme::scale()));
                }),
            )
    }

    pub(super) fn toggle_sidebar(&mut self, cx: &mut Context<Self>) {
        self.sidebar_collapsed = !self.sidebar_collapsed;
        if let Some(dir) = &self.preferences
            && let Err(error) = save_sidebar_collapsed(dir, self.sidebar_collapsed)
        {
            self.error = Some(format!("Could not save the sidebar setting: {error}"));
        }
        self.try_failed_servers(cx);
        cx.notify();
    }

    pub(super) fn sidebar_button(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let (label, tooltip) = if self.sidebar_collapsed {
            ("Show sidebar", "Show sidebar (⌃⌘S)")
        } else {
            ("Hide sidebar", "Hide sidebar (⌃⌘S)")
        };
        let button = Button::new("toggle-sidebar")
            .ghost()
            .size(theme::ui(TOOLBAR_BUTTON))
            .icon(if self.sidebar_collapsed {
                IconName::PanelLeftOpen
            } else {
                IconName::PanelLeftClose
            })
            .accessibility_label(label)
            .on_click(cx.listener(|shell, click: &gpui::ClickEvent, window, cx| {
                shell.restore_page_after_click(click, window, cx);
                shell.toggle_sidebar(cx);
            }));
        hinted("toggle-sidebar-hint", tooltip, Place::Toolbar, button)
    }

    pub(super) fn control_button(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let tab = self.own_page();
        let held = tab.is_some_and(|tab| tab.held_by_you);
        let (label, action) = control_action(held);
        let tab = tab.map(|tab| tab.tab.clone());
        let button = Button::new("tab-control")
            .ghost()
            .size(theme::ui(TOOLBAR_BUTTON))
            .icon(IconName::Hand)
            .selected(held)
            .accessibility_label(label)
            .disabled(tab.is_none() || !self.can_act())
            .on_click(
                cx.listener(move |shell, click: &gpui::ClickEvent, window, cx| {
                    shell.restore_page_after_click(click, window, cx);
                    if let Some(tab) = &tab {
                        shell.send(action(tab.clone()), cx);
                    }
                }),
            );
        hinted("tab-control-hint", label, Place::Toolbar, button)
    }

    pub(super) fn sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let collapsed = self.sidebar_collapsed;
        // In a low window the sessions here and on servers give way first, and
        // up to three tabs only once those have.
        let tabs = self.frame.tabs().len() + self.personal.tabs.len();
        let kept = tabs.min(3) as f32 * (ROW_HEIGHT + 2.);
        div()
            .id("sidebar")
            .relative()
            .w(px(self.sidebar_width()))
            .h_full()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .border_r_1()
            .border_color(theme::LINE)
            // The traffic lights sit in this strip; it also moves the window.
            .child(
                self.window_drag_area("sidebar-titlebar", cx)
                    .h(theme::ui(TOOLBAR_HEIGHT)),
            )
            .when(self.settings_open(), |sidebar| {
                sidebar
                    .child(section_header("SETTINGS", collapsed))
                    .children(self.settings_nav(cx))
            })
            .when(!self.settings_open(), |sidebar| {
                sidebar.child(self.home_entry(cx)).child(
                    div()
                        .flex_grow_1()
                        .flex_basis(theme::ui(SECTION_HEIGHT + kept))
                        .min_h(theme::ui(SECTION_HEIGHT))
                        .flex()
                        .flex_col()
                        .child(self.prepare_tabs(cx)),
                )
            })
            .when(!collapsed && !self.settings_open(), |sidebar| {
                sidebar
                    .child(self.sessions_section(cx))
                    .children(self.servers_section(cx))
            })
            .child(self.usage_footer())
            .child(self.settings_entry(cx))
            .when(!collapsed, |sidebar| sidebar.child(self.resize_handle(cx)))
    }

    fn home_entry(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        hinted(
            "home-entry-hint",
            "Home",
            Place::Sidebar(self.sidebar_width()),
            Button::new("home-entry")
                .ghost()
                .small()
                .w_full()
                .icon(IconName::House)
                .when(!self.sidebar_collapsed, |button| button.label("Home"))
                .selected(self.home_visible())
                .accessibility_label("Home")
                .disabled(!self.can_act())
                .on_click(cx.listener(|shell, _, window, cx| shell.show_home(window, cx))),
        )
    }

    fn prepare_tabs(&self, cx: &mut Context<Self>) -> Entity<TabsView> {
        let can_act = self.can_act();
        let own = self.own_page();
        let personal = self.personal_tab();
        let window_rows = self.frame.tabs().iter().map(|tab| {
            let active = own.is_some_and(|own| own.tab == tab.tab);
            let asleep = self.tab_is_asleep(&tab.tab);
            let holder = self.frame.notes().holder(&tab.tab);
            let label = tab_label(tab);
            TabItem {
                target: TabTarget {
                    tab: tab.tab.clone(),
                    kind: TabKind::Window,
                },
                tooltip: tab_tooltip(tab, holder, &label, asleep),
                label,
                url: tab.url.clone(),
                agents: tab.agents().map(|agent| agent.mark.clone()).collect(),
                claimed: holder.is_some(),
                held: tab.held_by_you,
                asks: !active && self.personal.asks(&Kind::Window, &tab.tab),
                asleep,
                loading: tab.loading,
                active,
                closable: can_act,
            }
        });
        let personal_rows = self.personal.tabs.iter().map(|page| {
            let tab = &page.tab;
            let active = personal == Some(tab);
            let access = self.personal.access(tab);
            let title = page
                .row
                .as_ref()
                .map(|row| row.title.as_str())
                .filter(|title| !title.is_empty())
                .unwrap_or("New tab");
            let label = SharedString::from(title.to_owned());
            let agents = self.personal.agents(tab);
            TabItem {
                target: TabTarget {
                    tab: tab.clone(),
                    kind: if page.webkit.is_some() {
                        TabKind::WebKit
                    } else {
                        TabKind::Chromium
                    },
                },
                tooltip: personal_tooltip(&label, agents.iter().copied()),
                label,
                url: String::new(),
                agents: agents.iter().map(|agent| agent.mark.clone()).collect(),
                claimed: false,
                held: access.is_some_and(|access| access.held),
                asks: !active && self.personal.asks(&Kind::Personal, tab),
                asleep: false,
                loading: false,
                active,
                closable: true,
            }
        });
        let facts = TabsFacts {
            rows: window_rows.chain(personal_rows).collect(),
            width: self.sidebar_width(),
            collapsed: self.sidebar_collapsed,
            can_act,
            starting_chromium: self.personal.opening,
        };
        self.tabs_ui
            .view
            .update(cx, |view, _| view.set_facts(facts));
        self.tabs_ui.view.clone()
    }

    fn tabs_event(
        &mut self,
        _: &Entity<TabsView>,
        event: &TabsEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (target, action) = match event {
            TabsEvent::NewTab => return self.show_home(window, cx),
            TabsEvent::EngineMenu(at) => return self.show_engine_menu(*at, window, cx),
            TabsEvent::Tab(target, action) => (target, action),
        };
        let tab = &target.tab;
        // A rendered row can outlive the tab that supplied it.
        let kind = match target.kind {
            TabKind::Window if self.frame.tabs().iter().any(|row| row.tab == *tab) => Kind::Window,
            TabKind::Chromium | TabKind::WebKit
                if self.personal.page(tab).is_some_and(|page| {
                    page.webkit.is_some() == (target.kind == TabKind::WebKit)
                }) =>
            {
                Kind::Personal
            }
            _ => return,
        };
        match action {
            TabAction::Select => {
                self.control(&kind, TabCommand::Select(tab.clone()), window, cx);
            }
            TabAction::Close(click) => {
                if kind == Kind::Window {
                    if !self.can_act() {
                        return;
                    }
                    self.restore_page_after_click(click, window, cx);
                }
                self.control(&kind, TabCommand::Close(tab.clone()), window, cx);
            }
            TabAction::Menu(at) if kind == Kind::Personal => {
                self.show_personal_menu(tab.clone(), *at, window, cx);
            }
            TabAction::Menu(at) => {
                if self.share_conn().is_some() {
                    // The menu waits for whether an agent holds the tab (#565).
                    self.send_share(
                        ShareCommand::Menu {
                            tab: tab.clone(),
                            at: *at,
                        },
                        cx,
                    );
                } else {
                    self.show_tab_menu(tab.clone(), *at, false, window, cx);
                }
            }
        }
    }

    fn show_engine_menu(&self, at: Point<Pixels>, window: &gpui::Window, cx: &mut Context<Self>) {
        let items = vec![
            ("New WebKit Tab".to_owned(), self.can_act()),
            (
                "New Chromium Tab".to_owned(),
                self.can_act() && !self.personal.opening,
            ),
        ];
        self.show_menu(
            items,
            at,
            popup::Corner::TopLeft,
            window,
            cx,
            |shell, index, cx| match index {
                0 => {
                    shell.open_webkit_tab(cx);
                }
                _ => shell.open_personal(cx),
            },
        );
    }

    /// Shows a native menu with its `corner` at `at`, as a GPUI menu would
    /// draw under the page; `pick` gets the index the person chose.
    pub(super) fn show_menu(
        &self,
        items: Vec<(String, bool)>,
        at: Point<Pixels>,
        corner: popup::Corner,
        window: &gpui::Window,
        cx: &mut Context<Self>,
        pick: impl FnOnce(&mut Self, usize, &mut Context<Self>) + 'static,
    ) {
        let Some(view) = chrome_view(window) else {
            return;
        };
        let at = NSPoint::new(f64::from(at.x), f64::from(at.y));
        let (picked, chosen) = oneshot::channel();
        popup::show_list(items, view.retain(), at, corner, picked);
        cx.spawn(async move |shell, cx| {
            if let Ok(index) = chosen.await {
                let _ = shell.update(cx, |shell, cx| pick(shell, index, cx));
            }
        })
        .detach();
    }

    /// Take control or Hand back, then Copy for Agent, or Stop Sharing while
    /// an agent holds the tab (`shared`).
    pub(super) fn show_tab_menu(
        &self,
        tab: Tab,
        at: Point<Pixels>,
        shared: bool,
        window: &gpui::Window,
        cx: &mut Context<Self>,
    ) {
        let row = self.frame.tabs().iter().find(|row| row.tab == tab);
        let (label, action) = control_action(row.is_some_and(|row| row.held_by_you));
        let enabled = row.is_some() && self.can_act();
        let conn = self.share_conn();
        let share = if shared {
            "Stop Sharing"
        } else {
            "Copy for Agent"
        };
        let items = vec![
            (label.to_owned(), enabled),
            (share.to_owned(), enabled && conn.is_some()),
        ];
        self.show_menu(
            items,
            at,
            popup::Corner::TopLeft,
            window,
            cx,
            move |shell, index, cx| {
                // The tab may have closed, or the window reconnected to a
                // workspace that reuses its id, while the menu was open.
                if !shell.frame.tabs().iter().any(|row| row.tab == tab) {
                    return;
                }
                match index {
                    0 => drop(shell.send(action(tab), cx)),
                    _ if shell.share_conn() != conn => {}
                    _ if shared => shell.send_share(ShareCommand::Stop(tab), cx),
                    _ => shell.send_share(ShareCommand::Copy { tab, notes: false }, cx),
                }
            },
        );
    }

    fn usage_footer(&self) -> impl IntoElement {
        // The last frame stays after the connection, its tabs do not.
        let mut totals = self.frame.usage().filter(|_| self.connected).cloned();
        if let Some(usage) = &mut totals {
            usage.loaded_tabs += self.personal.tabs.len() as u64;
        }
        let usage = totals.as_ref();
        let label = usage.map(usage_label);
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
            .when(self.sidebar_collapsed, |footer| footer.justify_center())
            .when_some(usage, |footer, usage| {
                footer
                    .child(
                        div()
                            .debug_selector(|| "usage-dot".to_owned())
                            .size(theme::ui(6.))
                            .flex_shrink_0()
                            .rounded_full()
                            .bg(theme::POSITIVE),
                    )
                    .child(if self.sidebar_collapsed {
                        format!("{}", usage.loaded_tabs)
                    } else {
                        label.clone().unwrap_or_default()
                    })
            })
            .when_some(label, |footer, label| {
                let place = Place::Sidebar(self.sidebar_width());
                footer
                    .tooltip(move |window, cx| sidebar_hint::build(&label, None, place, window, cx))
            })
    }

    /// An empty strip of chrome that moves the window, as a title bar would.
    pub(super) fn window_drag_area(
        &self,
        id: &'static str,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        div()
            .id(id)
            .flex_shrink_0()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|shell, event: &gpui::MouseDownEvent, window, _| {
                    // A button that took the press prevents the default.
                    let free = !window.default_prevented();
                    shell.drag_window = free && event.click_count == 1;
                    if free && event.click_count == 2 {
                        window.titlebar_double_click();
                    }
                }),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|shell, _, _, _| shell.drag_window = false),
            )
            .on_mouse_move(
                cx.listener(|shell, event: &gpui::MouseMoveEvent, window, _| {
                    if std::mem::take(&mut shell.drag_window)
                        && event.pressed_button == Some(MouseButton::Left)
                    {
                        window.start_window_move();
                    }
                }),
            )
    }
}

pub(super) fn clamp_width(width: f32) -> f32 {
    width.clamp(MIN_WIDTH, MAX_WIDTH)
}

fn control_action(held: bool) -> (&'static str, fn(Tab) -> Action) {
    if held {
        ("Hand back", Action::HandBack)
    } else {
        ("Take control", Action::TakeControl)
    }
}
