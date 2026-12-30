//! The list of the window's tabs with its header: a new tab, the menu of
//! engines, and each tab with what marks it. Beside a native page only the
//! window can draw a hint, so it passes in how.

use std::cell::Cell;
use std::rc::Rc;

use clast_browser_sdk::{AgentMark, Tab, TabAgent};
use gpui::{
    AnyView, App, Bounds, ClickEvent, Context, Div, ElementId, EventEmitter, MouseButton,
    MouseDownEvent, Pixels, Point, ScrollHandle, SharedString, Stateful, Window, div, prelude::*,
    relative,
};
use gpui_component::{
    Disableable as _, ElementExt as _, Icon, Sizable as _,
    button::{Button, ButtonVariants as _},
    tooltip::Tooltip,
};
use gpui_kit_assets::IconName;

use super::{sessions::agent_chip, theme};
use crate::TabRow;

pub(crate) const SECTION_HEIGHT: f32 = 28.;
pub(crate) const ROW_HEIGHT: f32 = 30.;
const NEW_TAB_BUTTON: f32 = 20.;
const ENGINE_CHEVRON: f32 = 16.;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TabKind {
    Window,
    Chromium,
    WebKit,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TabTarget {
    pub tab: Tab,
    pub kind: TabKind,
}

pub(crate) struct TabItem {
    pub target: TabTarget,
    pub label: SharedString,
    pub tooltip: SharedString,
    pub url: String,
    /// Of each agent that has the tab.
    pub agents: Vec<AgentMark>,
    pub claimed: bool,
    pub held: bool,
    pub asks: bool,
    pub asleep: bool,
    pub loading: bool,
    pub active: bool,
    pub closable: bool,
}

impl TabItem {
    /// The row of a tab of the window's own workspace. `holder` is the agent
    /// its notes go to.
    pub(crate) fn of_window(
        row: &TabRow,
        holder: Option<&str>,
        asleep: bool,
        active: bool,
    ) -> Self {
        let label = tab_label(row);
        Self {
            target: TabTarget {
                tab: row.tab.clone(),
                kind: TabKind::Window,
            },
            tooltip: tab_tooltip(row, holder, &label, asleep),
            label,
            url: row.url.clone(),
            agents: row.agents().map(|agent| agent.mark.clone()).collect(),
            claimed: holder.is_some(),
            held: row.held_by_you,
            asks: false,
            asleep,
            loading: row.loading,
            active,
            closable: true,
        }
    }
}

#[derive(Default)]
pub(crate) struct TabsFacts {
    pub rows: Vec<TabItem>,
    pub width: f32,
    pub collapsed: bool,
    pub can_act: bool,
    pub starting_chromium: bool,
}

#[derive(Clone)]
pub(crate) enum TabsEvent {
    Tab(TabTarget, TabAction),
    NewTab,
    EngineMenu(Point<Pixels>),
}

#[derive(Clone)]
pub(crate) enum TabAction {
    Select,
    Close(ClickEvent),
    Menu(Point<Pixels>),
}

#[derive(Clone, Copy)]
pub(crate) enum HintPlace {
    Sidebar(f32),
    Pointer,
}

type TabsHint = fn(&str, HintPlace, &mut Window, &mut App) -> AnyView;

pub(crate) struct TabsView {
    facts: TabsFacts,
    scroll: ScrollHandle,
    hint: TabsHint,
    new_tab: &'static str,
    close_tab: &'static str,
    /// The window opens tabs in more than one engine.
    engines: bool,
}

impl EventEmitter<TabsEvent> for TabsView {}

impl TabsView {
    pub(crate) fn new(hint: Option<TabsHint>) -> Self {
        Self {
            facts: TabsFacts::default(),
            scroll: ScrollHandle::new(),
            hint: hint
                .unwrap_or(|text, _, window, cx| Tooltip::new(text.to_owned()).build(window, cx)),
            new_tab: "New tab (⌘T)",
            close_tab: "Close tab (⌘W)",
            engines: true,
        }
    }

    /// For a window whose keys are not the Mac's.
    pub(crate) fn with_hints(mut self, new_tab: &'static str, close_tab: &'static str) -> Self {
        (self.new_tab, self.close_tab) = (new_tab, close_tab);
        self
    }

    /// For a window that opens tabs in one engine only.
    pub(crate) fn with_one_engine(mut self) -> Self {
        self.engines = false;
        self
    }

    pub(crate) fn set_facts(&mut self, facts: TabsFacts) {
        self.facts = facts;
    }

    pub(crate) fn scroll_to_item(&self, index: usize) {
        self.scroll.scroll_to_item(index);
    }

    fn hinted(
        &self,
        id: impl Into<ElementId>,
        text: &'static str,
        place: HintPlace,
        child: impl IntoElement,
    ) -> Stateful<Div> {
        let hint = self.hint;
        div()
            .id(id)
            .flex_shrink_0()
            .tooltip(move |window, cx| hint(text, place, window, cx))
            .child(child)
    }

    fn new_tab_buttons(&self, cx: &mut Context<Self>) -> Div {
        // Where the menu drops from, for a click and a key alike.
        let anchor = Rc::new(Cell::new(Bounds::default()));
        let (measured, dropped) = (anchor.clone(), anchor.clone());
        let place = HintPlace::Sidebar(self.facts.width);
        div()
            .flex()
            .items_center()
            .child(
                self.hinted(
                    "new-tab-hint",
                    self.new_tab,
                    place,
                    Button::new("new-tab")
                        .ghost()
                        .xsmall()
                        .size(theme::ui(NEW_TAB_BUTTON))
                        .icon(IconName::Plus)
                        .accessibility_label("New tab")
                        .disabled(!self.facts.can_act)
                        .on_click(cx.listener(|_, _, _, cx| cx.emit(TabsEvent::NewTab))),
                )
                .debug_selector(|| "new-tab-hint".into())
                .when(self.engines, |button| {
                    button.on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |_, _, _, cx| {
                            cx.stop_propagation();
                            cx.emit(TabsEvent::EngineMenu(anchor.get().bottom_left()));
                        }),
                    )
                }),
            )
            .children(self.engines.then(|| {
                self.hinted(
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
                        .disabled(!self.facts.can_act)
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.emit(TabsEvent::EngineMenu(dropped.get().bottom_left()));
                        })),
                )
                .debug_selector(|| "new-tab-engine-hint".into())
            }))
            .on_prepaint(move |bounds, _, _| measured.set(bounds))
    }

    fn tab_row(&self, item: &TabItem, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let target = item.target.clone();
        let select = target.clone();
        let close = target.clone();
        let select = cx.listener(move |_, _: &ClickEvent, _, cx| {
            cx.emit(TabsEvent::Tab(select.clone(), TabAction::Select));
        });
        let close = cx.listener(move |_, click: &ClickEvent, _, cx| {
            cx.emit(TabsEvent::Tab(
                close.clone(),
                TabAction::Close(click.clone()),
            ));
        });
        let menu = cx.listener(move |_, press: &MouseDownEvent, _, cx| {
            cx.stop_propagation();
            cx.emit(TabsEvent::Tab(
                target.clone(),
                TabAction::Menu(press.position),
            ));
        });

        match item.target.kind {
            TabKind::Window => self
                .window_row(item, select, close)
                .on_mouse_down(MouseButton::Right, menu)
                .into_any_element(),
            TabKind::Chromium | TabKind::WebKit => self
                .personal_row(item, select, close)
                .on_mouse_down(MouseButton::Right, menu)
                .into_any_element(),
        }
    }

    /// The marks a row shows. The rail has room for one: the tooltip names
    /// the others.
    fn chips<'a>(&self, item: &'a TabItem) -> impl Iterator<Item = &'a AgentMark> + use<'a> {
        let room = match self.facts.collapsed {
            true => 1,
            false => usize::MAX,
        };
        item.agents.iter().take(room)
    }

    fn window_row(
        &self,
        item: &TabItem,
        select: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
        close: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Stateful<Div> {
        let tab = &item.target.tab;
        let active = item.active;
        let label = &item.label;
        let cross = format!("close-{}", tab.0);
        let chips = self.chips(item).enumerate().map(|(nth, mark)| {
            let selector = match nth {
                0 => format!("tab-agent-{}", tab.0),
                _ => format!("tab-agent-{}-{nth}", tab.0),
            };
            agent_chip(mark).debug_selector(|| selector)
        });
        let row = div()
            .id(SharedString::from(format!("tab-{}", tab.0)))
            .debug_selector(|| format!("tab-{}", tab.0))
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
            .when(item.asleep, |row| row.opacity(0.55));
        let place = HintPlace::Sidebar(self.facts.width);
        let (hint, tooltip, close_tab) = (self.hint, item.tooltip.clone(), self.close_tab);
        let title = move |window: &mut Window, cx: &mut App| hint(&tooltip, place, window, cx);
        if self.facts.collapsed {
            row.justify_center()
                .tooltip(title)
                .on_click(select)
                .child(favicon(&item.url, label))
                // Into the list's padding: further right, the chip or a badge
                // covers the favicon's letter.
                .children(chips.map(|chip| {
                    chip.w(theme::ui(18.))
                        .absolute()
                        .top_0()
                        .left(-theme::ui(4.))
                }))
                .when(item.loading, |row| {
                    row.child(
                        activity_dot()
                            .absolute()
                            .top(theme::ui(5.))
                            .right(theme::ui(7.)),
                    )
                })
                .when(item.held, |row| {
                    row.child(held_marker().absolute().bottom_0().right(-theme::ui(4.)))
                })
                .when(item.asks, |row| {
                    row.child(
                        self.asks_marker(tab)
                            .absolute()
                            .top_0()
                            .right(-theme::ui(4.)),
                    )
                })
                .when(item.claimed, |row| {
                    row.child(claim_marker().absolute().bottom_0().left(-theme::ui(4.)))
                })
        } else {
            row.gap_0()
                .pr(theme::ui(3.))
                .child(
                    // The title takes the click so the × only closes its tab.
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
                        .child(favicon(&item.url, label))
                        .child(
                            div()
                                .debug_selector(|| "tab-label".into())
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .child(label.clone()),
                        )
                        .when(item.asleep, |row| {
                            row.child(
                                Icon::new(IconName::Moon)
                                    .size(theme::ui(12.))
                                    .text_color(theme::FG_3),
                            )
                        })
                        .when(item.loading, |row| row.child(activity_dot()))
                        .children(chips)
                        .when(item.claimed, |row| row.child(claim_marker()))
                        .when(item.held, |row| row.child(held_marker()))
                        .when(item.asks, |row| row.child(self.asks_marker(tab))),
                )
                .child(
                    div()
                        .id("close-hint")
                        .debug_selector(|| cross.clone())
                        .when(item.closable, |slot| {
                            slot.tooltip(move |window, cx| hint(close_tab, place, window, cx))
                        })
                        .flex_shrink_0()
                        // The active row keeps its close button; others show it on hover.
                        .when(!active, |slot| {
                            slot.invisible()
                                .group_hover("tab-row", |slot| slot.visible())
                        })
                        .child(
                            Button::new(SharedString::from(cross))
                                .ghost()
                                .small()
                                .size(theme::ui(22.))
                                .icon(IconName::Close)
                                .accessibility_label(format!("Close {label}"))
                                .disabled(!item.closable)
                                .on_click(close),
                        ),
                )
        }
    }

    fn personal_row(
        &self,
        item: &TabItem,
        select: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
        close: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Stateful<Div> {
        let tab = &item.target.tab;
        let chips = self.chips(item).enumerate().map(|(nth, mark)| {
            let selector = format!("chromium-agent-{}-{nth}", tab.0);
            agent_chip(mark).debug_selector(|| selector)
        });
        let place = HintPlace::Sidebar(self.facts.width);
        let (hint, tooltip) = (self.hint, item.tooltip.clone());
        let (engine, short, close_label) = if item.target.kind == TabKind::WebKit {
            ("WebKit", "Wk", "Close WebKit tab")
        } else {
            ("Chromium", "Cr", "Close Chromium tab")
        };
        div()
            .id(SharedString::from(format!("chromium-row-{}", tab.0)))
            .tooltip(move |window, cx| hint(&tooltip, place, window, cx))
            .flex()
            .items_center()
            .gap(theme::ui(4.))
            .h(theme::ui(ROW_HEIGHT))
            .flex_shrink_0()
            .rounded(theme::RADIUS_SM)
            .when(item.active, |row| row.bg(theme::SURFACE_2))
            .child(
                // With the badges, which cover most of the rail.
                div()
                    .id(SharedString::from(format!("chromium-{}", tab.0)))
                    .debug_selector(|| format!("chromium-{}", tab.0))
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
                            .child(if self.facts.collapsed {
                                short.to_owned()
                            } else {
                                format!("{engine} · {}", item.label)
                            }),
                    )
                    .children(chips)
                    .when(item.held, |row| row.child(held_marker()))
                    .when(item.asks, |row| row.child(self.asks_marker(tab))),
            )
            .when(!self.facts.collapsed, |row| {
                row.child(
                    Button::new(SharedString::from(format!("close-chromium-{}", tab.0)))
                        .ghost()
                        .size(theme::ui(22.))
                        .icon(IconName::Close)
                        .accessibility_label(close_label)
                        .disabled(!item.closable)
                        .on_click(close),
                )
            })
    }

    fn asks_marker(&self, tab: &Tab) -> Stateful<Div> {
        self.hinted(
            SharedString::from(format!("asks-{}", tab.0)),
            "Waiting for your answer",
            HintPlace::Pointer,
            row_marker(IconName::Download, theme::INFO),
        )
    }
}

impl Render for TabsView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex_1()
            .min_h(theme::ui(SECTION_HEIGHT))
            .flex()
            .flex_col()
            .child(section_header("TABS", self.facts.collapsed).child(self.new_tab_buttons(cx)))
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
                    .track_scroll(&self.scroll)
                    .children(self.facts.rows.iter().map(|item| self.tab_row(item, cx)))
                    // The first start may download Chromium.
                    .when(self.facts.starting_chromium, |tabs| {
                        tabs.child(
                            div()
                                .id("chromium-starting")
                                .debug_selector(|| "chromium-starting".into())
                                .h(theme::ui(ROW_HEIGHT))
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .gap_2()
                                .px(theme::ui(8.))
                                .text_size(theme::ui(theme::TEXT_SM))
                                .text_color(theme::FG_3)
                                .child(activity_dot())
                                .when(!self.facts.collapsed, |row| row.child("Starting Chromium…")),
                        )
                    }),
            )
    }
}

/// The small caps label over the sidebar's list; the rail shows none.
pub(crate) fn section_header(label: &'static str, collapsed: bool) -> Div {
    div()
        .h(theme::ui(SECTION_HEIGHT))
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

/// The tab's label, then what its markers mean.
pub(crate) fn tab_tooltip(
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
    with_states(label, states)
}

/// The same for a tab of the person's own browser.
pub(crate) fn personal_tooltip<'a>(
    label: &SharedString,
    agents: impl Iterator<Item = &'a TabAgent>,
) -> SharedString {
    with_states(label, [used_by(agents)])
}

fn used_by<'a>(agents: impl Iterator<Item = &'a TabAgent>) -> Option<String> {
    let agents: Vec<_> = agents
        .map(|agent| format!("{} [{}]", agent.name, agent.mark.glyph))
        .collect();
    (!agents.is_empty()).then(|| format!("used by {}", agents.join(" and ")))
}

fn with_states(
    label: &SharedString,
    states: impl IntoIterator<Item = Option<String>>,
) -> SharedString {
    let states: Vec<_> = states.into_iter().flatten().collect();
    if states.is_empty() {
        label.clone()
    } else {
        format!("{label} ({})", states.join(", ")).into()
    }
}

/// The service reports no favicons, so each row shows its host's initial.
fn favicon(url: &str, label: &str) -> impl IntoElement {
    let host = url::Url::parse(url).ok().and_then(|url| {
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

fn activity_dot() -> Div {
    div()
        .size(theme::ui(6.))
        .flex_shrink_0()
        .rounded_full()
        .bg(theme::INFO)
}

/// An agent claimed the tab's notes (#823); the row's tooltip names it.
fn claim_marker() -> Div {
    row_marker(IconName::Bot, theme::INFO)
}

fn held_marker() -> Div {
    row_marker(IconName::CircleUser, theme::POSITIVE)
}

fn row_marker(icon: IconName, color: theme::Oklch) -> Div {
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

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use gpui::{Modifiers, TestAppContext, VisualTestContext, point, px};

    use super::*;

    type Events = Rc<RefCell<Vec<TabsEvent>>>;

    fn tabs(
        cx: &mut TestAppContext,
        can_act: bool,
        collapsed: bool,
    ) -> (Events, &mut VisualTestContext) {
        cx.update(crate::ui::init);
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut view = TabsView::new(None);
            view.set_facts(TabsFacts {
                rows: [
                    ("own", TabKind::Window),
                    ("private", TabKind::Chromium),
                    ("other", TabKind::WebKit),
                ]
                .into_iter()
                .map(|(id, kind)| TabItem {
                    target: TabTarget {
                        tab: Tab(id.into()),
                        kind,
                    },
                    label: "Page".into(),
                    tooltip: "Page".into(),
                    url: "https://example.com".into(),
                    agents: Vec::new(),
                    claimed: false,
                    held: false,
                    asks: false,
                    asleep: false,
                    loading: false,
                    active: kind == TabKind::Window,
                    closable: kind != TabKind::Window || can_act,
                })
                .collect(),
                width: if collapsed { 52. } else { 200. },
                collapsed,
                can_act,
                starting_chromium: true,
            });
            view
        });
        cx.simulate_resize(gpui::size(px(if collapsed { 52. } else { 200. }), px(260.)));
        let events = Events::default();
        let asked = events.clone();
        cx.update(|_, cx| {
            cx.subscribe(&view, move |_, event, _| {
                asked.borrow_mut().push(event.clone())
            })
            .detach();
        });
        cx.run_until_parked();
        (events, cx)
    }

    fn click(cx: &mut VisualTestContext, selector: &'static str) {
        let at = cx.debug_bounds(selector).expect(selector).center();
        cx.simulate_click(at, Modifiers::none());
        cx.run_until_parked();
    }

    #[gpui::test]
    fn a_window_with_one_engine_offers_no_other(cx: &mut TestAppContext) {
        cx.update(crate::ui::init);
        let (_, cx) = cx.add_window_view(|_, _| TabsView::new(None).with_one_engine());
        cx.run_until_parked();
        assert!(cx.debug_bounds("new-tab-hint").is_some());
        assert!(cx.debug_bounds("new-tab-engine-hint").is_none());
    }

    #[test]
    fn a_row_of_the_service_says_what_its_tab_does() {
        let mut row = TabRow::new(Tab("t1".into()));
        assert_eq!(TabItem::of_window(&row, None, false, true).label, "New tab");
        row.url = "https://example.test/".into();
        row.title = "Atlas".into();
        row.loading = true;
        let item = TabItem::of_window(&row, Some("Claude Code"), false, false);
        assert_eq!(item.label, "Atlas");
        assert_eq!(item.tooltip, "Atlas (notes go to Claude Code)");
        assert!(item.loading && item.claimed && item.closable && !item.active);
    }

    #[gpui::test]
    fn clicking_a_tab_label_selects_its_tab(cx: &mut TestAppContext) {
        let (events, cx) = tabs(cx, true, false);
        for (selector, id, kind) in [
            ("tab-own", "own", TabKind::Window),
            ("chromium-private", "private", TabKind::Chromium),
            ("chromium-other", "other", TabKind::WebKit),
        ] {
            click(cx, selector);
            assert!(matches!(
                events.borrow().as_slice(),
                [TabsEvent::Tab(target, TabAction::Select)]
                    if target.tab.0 == id && target.kind == kind
            ));
            events.borrow_mut().clear();
        }
    }

    #[gpui::test]
    fn clicking_close_only_closes_its_tab(cx: &mut TestAppContext) {
        let (events, cx) = tabs(cx, true, false);
        click(cx, "close-own");
        assert!(matches!(
            events.borrow().as_slice(),
            [TabsEvent::Tab(target, TabAction::Close(click))]
                if target.tab.0 == "own" && click.mouse_position().is_some()
        ));
    }

    #[gpui::test]
    fn a_right_click_asks_for_its_tabs_menu_at_the_pointer(cx: &mut TestAppContext) {
        let (events, cx) = tabs(cx, true, false);
        let at = cx.debug_bounds("tab-own").unwrap().origin + point(px(7.), px(4.));
        cx.simulate_event(MouseDownEvent {
            button: MouseButton::Right,
            position: at,
            click_count: 1,
            ..Default::default()
        });
        cx.run_until_parked();
        assert!(matches!(
            events.borrow().as_slice(),
            [TabsEvent::Tab(target, TabAction::Menu(position))]
                if target.tab.0 == "own" && *position == at
        ));
    }

    #[gpui::test]
    fn a_window_that_cannot_act_disables_new_and_close(cx: &mut TestAppContext) {
        let (events, cx) = tabs(cx, false, false);
        for id in ["close-own", "new-tab-hint", "new-tab-engine-hint"] {
            click(cx, id);
        }
        assert!(events.borrow().is_empty());
    }

    #[gpui::test]
    fn the_collapsed_list_keeps_tab_selection_and_leaves_out_close(cx: &mut TestAppContext) {
        let (events, cx) = tabs(cx, true, true);
        assert!(cx.debug_bounds("close-own").is_none());
        assert!(cx.debug_bounds("chromium-starting").is_some());
        click(cx, "tab-own");
        click(cx, "chromium-private");
        click(cx, "new-tab-hint");
        assert!(matches!(
            events.borrow().as_slice(),
            [
                TabsEvent::Tab(own, TabAction::Select),
                TabsEvent::Tab(personal, TabAction::Select),
                TabsEvent::NewTab
            ] if own.tab.0 == "own" && personal.tab.0 == "private"
        ));
    }
}
