use std::cell::Cell;
use std::rc::Rc;

use gpui::{
    Bounds, Context, Div, MouseButton, Pixels, Point, SharedString, Stateful, div, prelude::*, px,
    relative,
};
use gpui_component::{
    Disableable as _, ElementExt as _, Icon, Selectable as _, Sizable as _,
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
use crate::ui::sessions::agent_chip;
use crate::{Action, TabCommand, TabRow, save_sidebar_collapsed, save_sidebar_width, usage_label};
use clast_browser_sdk::{Tab, TabAgent};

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
const ROW_HEIGHT: f32 = 30.;
const NEW_TAB_BUTTON: f32 = 20.;
const ENGINE_CHEVRON: f32 = 16.;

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
            .when(!self.settings_open(), |sidebar| self.tab_list(sidebar, cx))
            .when(!collapsed && !self.settings_open(), |sidebar| {
                sidebar.child(self.sessions_section(cx))
            })
            .child(self.usage_footer())
            .child(self.settings_entry(cx))
            .when(!collapsed, |sidebar| sidebar.child(self.resize_handle(cx)))
    }

    fn tab_list(
        &self,
        sidebar: gpui::Stateful<gpui::Div>,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let place = Place::Sidebar(self.sidebar_width());
        sidebar
            .child(hinted(
                "home-entry-hint",
                "Home",
                place,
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
            ))
            .child(
                section_header("TABS", self.sidebar_collapsed)
                    .child(self.new_tab_buttons(place, cx)),
            )
            .child(
                div()
                    .id("tabs")
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .gap(theme::ui(2.))
                    .px(theme::ui(6.))
                    .overflow_y_scroll()
                    .track_scroll(&self.tab_scroll)
                    .children(self.frame.tabs().iter().map(|tab| self.tab_row(tab, cx)))
                    .children(self.personal.tabs.iter().map(|page| {
                        let tab = page.tab.clone();
                        let close = tab.clone();
                        let target = tab.clone();
                        let active = self.personal_tab() == Some(&tab);
                        let access = self.personal.access(&tab);
                        let agents = self.personal.agents(&tab);
                        let used_by = used_by(agents.iter().copied());
                        let chips = agents.into_iter().take(self.chip_room()).map(|agent| {
                            let selector = format!("chromium-agent-{}-{}", tab.0, agent.grant);
                            agent_chip(&agent.mark).debug_selector(|| selector)
                        });
                        let chips: Vec<_> = chips.collect();
                        let held = access.is_some_and(|access| access.held);
                        let asks = !active && self.personal.asks(&Kind::Personal, &tab);
                        let title = page
                            .row
                            .as_ref()
                            .map(|i| i.title.as_str())
                            .filter(|s| !s.is_empty())
                            .unwrap_or("New tab");
                        let tooltip: SharedString = match used_by {
                            Some(used_by) => format!("{title} ({used_by})").into(),
                            None => title.to_owned().into(),
                        };
                        let row = SharedString::from(format!("chromium-row-{}", tab.0));
                        let select = cx.listener(move |shell, _: &gpui::ClickEvent, window, cx| {
                            let select = TabCommand::Select(tab.clone());
                            shell.control(&Kind::Personal, select, window, cx);
                        });
                        div()
                            .id(row.clone())
                            .debug_selector(|| row.to_string())
                            .tooltip(move |window, cx| {
                                sidebar_hint::build(&tooltip, None, place, window, cx)
                            })
                            .flex()
                            .items_center()
                            .gap(theme::ui(4.))
                            .h(theme::ui(ROW_HEIGHT))
                            .flex_shrink_0()
                            .rounded(theme::RADIUS_SM)
                            .when(active, |row| row.bg(theme::SURFACE_2))
                            .on_mouse_down(
                                MouseButton::Right,
                                cx.listener(
                                    move |shell, press: &gpui::MouseDownEvent, window, cx| {
                                        cx.stop_propagation();
                                        let tab = target.clone();
                                        shell.show_personal_menu(tab, press.position, window, cx);
                                    },
                                ),
                            )
                            .child(
                                // With the badges, which cover most of the
                                // rail. Not the row, or the × would select
                                // its tab too.
                                div()
                                    .id(SharedString::from(format!("chromium-{}", page.tab.0)))
                                    .flex_1()
                                    .min_w_0()
                                    .h_full()
                                    .flex()
                                    .items_center()
                                    .gap(theme::ui(4.))
                                    .cursor_pointer()
                                    .on_click(select)
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .truncate()
                                            .text_size(theme::ui(theme::TEXT_SM))
                                            .child(if self.sidebar_collapsed {
                                                if page.webkit.is_some() { "Wk" } else { "Cr" }
                                                    .to_owned()
                                            } else if page.webkit.is_some() {
                                                format!("WebKit · {title}")
                                            } else {
                                                format!("Chromium · {title}")
                                            }),
                                    )
                                    .children(chips)
                                    .when(held, |row| row.child(held_marker()))
                                    .when(asks, |row| row.child(asks_marker(&page.tab))),
                            )
                            .when(!self.sidebar_collapsed, |row| {
                                row.child(
                                    Button::new(SharedString::from(format!(
                                        "close-chromium-{}",
                                        close.0
                                    )))
                                    .ghost()
                                    .size(theme::ui(22.))
                                    .icon(IconName::Close)
                                    .accessibility_label(if page.webkit.is_some() {
                                        "Close WebKit tab"
                                    } else {
                                        "Close Chromium tab"
                                    })
                                    .on_click(cx.listener(move |shell, _, window, cx| {
                                        let close = TabCommand::Close(close.clone());
                                        shell.control(&Kind::Personal, close, window, cx);
                                    })),
                                )
                            })
                    }))
                    // The first start may download Chromium.
                    .when(self.personal.opening, |tabs| {
                        tabs.child(
                            div()
                                .id("chromium-starting")
                                .h(theme::ui(ROW_HEIGHT))
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .gap_2()
                                .px(theme::ui(8.))
                                .text_size(theme::ui(theme::TEXT_SM))
                                .text_color(theme::FG_3)
                                .child(activity_dot())
                                .when(!self.sidebar_collapsed, |row| {
                                    row.child("Starting Chromium…")
                                }),
                        )
                    }),
            )
    }

    /// How many agents a row can mark. The rail has room for one: the tooltip
    /// names the others.
    fn chip_room(&self) -> usize {
        if self.sidebar_collapsed {
            1
        } else {
            usize::MAX
        }
    }

    /// The + button, and beside it a chevron with a menu of engines that a
    /// right click on + opens too.
    fn new_tab_buttons(&self, place: Place, cx: &mut Context<Self>) -> Div {
        // Where the menu drops from, for a click and a key alike.
        let anchor = Rc::new(Cell::new(Bounds::default()));
        let (measured, dropped) = (anchor.clone(), anchor.clone());
        div()
            .flex()
            .items_center()
            .child(
                hinted(
                    "new-tab-hint",
                    "New tab (⌘T)",
                    place,
                    Button::new("new-tab")
                        .ghost()
                        .xsmall()
                        .size(theme::ui(NEW_TAB_BUTTON))
                        .icon(IconName::Plus)
                        .accessibility_label("New tab")
                        .disabled(!self.can_act())
                        .on_click(cx.listener(|shell, _, window, cx| shell.show_home(window, cx))),
                )
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |shell, _, window, cx| {
                        cx.stop_propagation();
                        shell.show_engine_menu(anchor.get().bottom_left(), window, cx);
                    }),
                ),
            )
            .child(hinted(
                "new-tab-engine-hint",
                "New tab in another engine",
                place,
                Button::new("new-tab-engine")
                    .ghost()
                    .xsmall()
                    .w(theme::ui(ENGINE_CHEVRON))
                    .h(theme::ui(NEW_TAB_BUTTON))
                    .px_0()
                    .icon(Icon::new(IconName::ChevronDown).size(theme::ui(10.)))
                    .accessibility_label("New tab in another engine")
                    .disabled(!self.can_act())
                    .on_click(cx.listener(move |shell, _, window, cx| {
                        shell.show_engine_menu(dropped.get().bottom_left(), window, cx);
                    })),
            ))
            .on_prepaint(move |bounds, _, _| measured.set(bounds))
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

    fn tab_row(&self, tab: &TabRow, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let active = self.own_page().is_some_and(|own| own.tab == tab.tab);
        let label = tab_label(tab);
        let select = tab.tab.clone();
        let close = tab.tab.clone();
        let target = tab.tab.clone();
        let cross = format!("close-{}", tab.tab.0);
        let asleep = self.tab_is_asleep(&tab.tab);
        let held = tab.held_by_you;
        let claimant = self.frame.notes().holder(&tab.tab);
        let chips = tab
            .agents()
            .take(self.chip_room())
            .enumerate()
            .map(|(nth, agent)| {
                let selector = match nth {
                    0 => format!("tab-agent-{}", tab.tab.0),
                    _ => format!("tab-agent-{}-{nth}", tab.tab.0),
                };
                agent_chip(&agent.mark).debug_selector(|| selector)
            });
        let asks = !active && self.personal.asks(&Kind::Window, &tab.tab);
        let tooltip = tab_tooltip(tab, claimant, &label, asleep);
        let row = div()
            .id(SharedString::from(format!("tab-{}", tab.tab.0)))
            .group("tab-row")
            .relative()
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
            // A sleeping tab shows its last screenshot until selected (#671).
            .when(asleep, |row| row.opacity(0.55));
        let select = cx.listener(move |shell, _: &gpui::ClickEvent, window, cx| {
            let select = TabCommand::Select(select.clone());
            shell.control(&Kind::Window, select, window, cx);
        });
        let place = Place::Sidebar(self.sidebar_width());
        let title = move |window: &mut gpui::Window, cx: &mut gpui::App| {
            sidebar_hint::build(&tooltip, None, place, window, cx)
        };
        let row = if self.sidebar_collapsed {
            row.justify_center()
                .tooltip(title)
                .on_click(select)
                .child(favicon(tab, &label))
                // Into the list's padding: further right, the chip or a badge
                // covers the favicon's letter.
                .children(chips.map(|chip| {
                    chip.w(theme::ui(18.))
                        .absolute()
                        .top_0()
                        .left(-theme::ui(4.))
                }))
                .when(tab.loading, |row| {
                    row.child(
                        activity_dot()
                            .absolute()
                            .top(theme::ui(5.))
                            .right(theme::ui(7.)),
                    )
                })
                .when(held, |row| {
                    row.child(held_marker().absolute().bottom_0().right(-theme::ui(4.)))
                })
                .when(asks, |row| {
                    row.child(
                        asks_marker(&tab.tab)
                            .absolute()
                            .top_0()
                            .right(-theme::ui(4.)),
                    )
                })
                .when(claimant.is_some(), |row| {
                    row.child(claim_marker().absolute().bottom_0().left(-theme::ui(4.)))
                })
        } else {
            row.gap_0()
                .pr(theme::ui(3.))
                .child(
                    // Not the row, or the × would select its tab too.
                    div()
                        .id("title")
                        .on_click(select)
                        .pl(theme::ui(8.))
                        .pr_2()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .flex()
                        .items_center()
                        .gap_2()
                        .tooltip(title)
                        .child(favicon(tab, &label))
                        .child(div().flex_1().min_w_0().truncate().child(label.clone()))
                        .when(asleep, |row| {
                            row.child(
                                Icon::new(IconName::Moon)
                                    .size(theme::ui(12.))
                                    .text_color(theme::FG_3),
                            )
                        })
                        .when(tab.loading, |row| row.child(activity_dot()))
                        .children(chips)
                        .when(claimant.is_some(), |row| row.child(claim_marker()))
                        .when(held, |row| row.child(held_marker()))
                        .when(asks, |row| row.child(asks_marker(&tab.tab))),
                )
                .child(
                    div()
                        .id("close-hint")
                        .debug_selector(|| cross.clone())
                        .when(self.can_act(), |slot| {
                            slot.tooltip(move |window, cx| {
                                sidebar_hint::build("Close tab (⌘W)", None, place, window, cx)
                            })
                        })
                        .flex_shrink_0()
                        // The active row keeps its close button; others show it on hover.
                        .when(!active, |slot| {
                            slot.invisible()
                                .group_hover("tab-row", |slot| slot.visible())
                        })
                        .child(
                            Button::new(SharedString::from(cross.clone()))
                                .ghost()
                                .small()
                                .size(theme::ui(22.))
                                .icon(IconName::Close)
                                .accessibility_label(format!("Close {label}"))
                                .disabled(!self.can_act())
                                .on_click(cx.listener(
                                    move |shell, click: &gpui::ClickEvent, window, cx| {
                                        shell.restore_page_after_click(click, window, cx);
                                        let close = TabCommand::Close(close.clone());
                                        shell.control(&Kind::Window, close, window, cx);
                                    },
                                )),
                        ),
                )
        };
        row.on_mouse_down(
            MouseButton::Right,
            cx.listener(move |shell, press: &gpui::MouseDownEvent, window, cx| {
                cx.stop_propagation();
                let (tab, at) = (target.clone(), press.position);
                if shell.share_conn().is_some() {
                    // The menu waits for whether an agent holds the tab (#565).
                    shell.send_share(ShareCommand::Menu { tab, at }, cx);
                } else {
                    shell.show_tab_menu(tab, at, false, window, cx);
                }
            }),
        )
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
        let mut totals = self.frame.usage().cloned();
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

/// The small caps label over the sidebar's list; the rail shows none.
fn section_header(label: &'static str, collapsed: bool) -> gpui::Div {
    div()
        .h(theme::ui(28.))
        .flex_shrink_0()
        .flex()
        .items_center()
        .map(|header| {
            if collapsed {
                header.justify_center()
            } else {
                header
                    .justify_between()
                    .pl(theme::ui(14.))
                    .pr(theme::ui(9.))
                    .text_size(theme::ui(theme::TEXT_XS))
                    .text_color(theme::FG_3)
                    .child(label)
            }
        })
}

pub(super) fn clamp_width(width: f32) -> f32 {
    width.clamp(MIN_WIDTH, MAX_WIDTH)
}

fn tab_label(tab: &TabRow) -> SharedString {
    let title = tab.title.trim();
    if !title.is_empty() && title != "about:blank" {
        title.to_owned()
    } else if tab.url == "about:blank" {
        "New tab".into()
    } else {
        tab.url.clone()
    }
    .into()
}

fn used_by<'a>(agents: impl Iterator<Item = &'a TabAgent>) -> Option<String> {
    let agents: Vec<_> = agents
        .map(|agent| format!("{} [{}]", agent.name, agent.mark.glyph))
        .collect();
    (!agents.is_empty()).then(|| format!("used by {}", agents.join(" and ")))
}

/// The tab's label, then what its markers mean.
pub(super) fn tab_tooltip(
    tab: &TabRow,
    holder: Option<&str>,
    label: &SharedString,
    asleep: bool,
) -> SharedString {
    let states = [
        used_by(tab.agents()),
        asleep.then(|| "sleeping".to_owned()),
        tab.held_by_you.then(|| "held by you".to_owned()),
        holder.map(|holder| format!("notes go to {holder}")),
    ];
    let states: Vec<_> = states.into_iter().flatten().collect();
    if states.is_empty() {
        label.clone()
    } else {
        format!("{label} ({})", states.join(", ")).into()
    }
}

/// The service reports no favicons, so each row shows its host's initial.
fn favicon(tab: &TabRow, label: &str) -> impl IntoElement {
    let host = url::Url::parse(&tab.url).ok().and_then(|url| {
        url.host_str()
            .map(|host| host.trim_start_matches("www.").to_owned())
    });
    // An IP address has no useful initial, so it falls back to the title.
    let initial = host
        .as_deref()
        .filter(|host| host.starts_with(char::is_alphabetic))
        .unwrap_or(label)
        .chars()
        .find(|c| c.is_alphanumeric())
        .map_or_else(String::new, |c| c.to_uppercase().collect());
    div()
        .size(theme::ui(16.))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .rounded(theme::RADIUS_XS)
        .bg(theme::SURFACE_3)
        .text_color(theme::FG)
        .text_size(theme::ui(9.))
        .line_height(relative(1.))
        .font_weight(gpui::FontWeight::BOLD)
        .child(initial)
}

fn activity_dot() -> gpui::Div {
    div()
        .size(theme::ui(6.))
        .flex_shrink_0()
        .rounded_full()
        .bg(theme::INFO)
}

fn control_action(held: bool) -> (&'static str, fn(Tab) -> Action) {
    if held {
        ("Hand back", Action::HandBack)
    } else {
        ("Take control", Action::TakeControl)
    }
}

/// An agent claimed the tab's notes (#823); the row's tooltip names it.
fn claim_marker() -> gpui::Div {
    row_marker(IconName::Bot, theme::INFO)
}

fn held_marker() -> gpui::Div {
    row_marker(IconName::CircleUser, theme::POSITIVE)
}

fn asks_marker(tab: &Tab) -> gpui::Stateful<gpui::Div> {
    let id = SharedString::from(format!("asks-{}", tab.0));
    let marker = row_marker(IconName::Download, theme::INFO);
    hinted(id, "Waiting for your answer", Place::Pointer, marker)
}

fn row_marker(icon: IconName, color: theme::Oklch) -> gpui::Div {
    div()
        .size(theme::ui(16.))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .rounded(theme::RADIUS_XS)
        .bg(theme::SURFACE_3)
        .child(Icon::new(icon).size(theme::ui(12.)).text_color(color))
}
