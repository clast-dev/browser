//! The toolbar over every page: the history buttons and the address, and for an
//! agent's tab who has control, the button that changes that, and what the
//! person can record or note. They get a row of their own where the address
//! would have too little room beside them.

use std::rc::Rc;

use clast_browser_sdk::DriveInput;
use gpui::{
    AnyElement, ClickEvent, Context, Div, Entity, EntityId, Pixels, SharedString, Window, deferred,
    div,
};
use gpui::{prelude::*, relative};
use gpui_component::{
    Disableable as _, Icon, Sizable as _,
    button::{Button, ButtonVariants as _},
};
use gpui_kit_assets::IconName;

use super::browser_window::{BrowserWindow, Leaving, readable};
use super::{Pending, WatchWindow, hint, suggestions};
use crate::suggest::Suggestion;
use crate::ui::address::AddressFacts;
use crate::ui::theme;
use crate::ui::toolbar::{BUTTON, GAP, HEIGHT, Travel};

/// The row for what concerns an agent's tab alone.
const CONTROLS: f32 = 34.;
/// A toolbar narrower than this has the word beside the address left out, and
/// the suggestions under its buttons too.
const SHORT_BELOW: f32 = 480.;
/// And one narrower than this has the controls of an agent's tab in a row of
/// their own.
const ONE_ROW_FROM: f32 = 680.;
/// And the narrowest has an icon for who has control.
const ICONS_BELOW: f32 = 300.;

fn icons(room: Pixels) -> bool {
    room < theme::ui(ICONS_BELOW)
}

/// They take control and hand it back.
const CONTROL_KEYS: &str = "Ctrl+Alt+H";

impl BrowserWindow {
    pub(super) fn toolbar(
        &self,
        room: Pixels,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let agent = self.agent().cloned();
        let one_row = room >= theme::ui(ONE_ROW_FROM);
        // The notes need the room of the address in a low window.
        let address = one_row
            || agent
                .as_ref()
                .is_none_or(|page| !page.read(cx).notes_need_room(window));
        let row = |height: f32| {
            div()
                .flex_none()
                .h(theme::ui(height))
                .px(theme::ui(10.))
                .flex()
                .items_center()
                .gap(theme::ui(GAP))
        };
        let beside = agent
            .as_ref()
            .filter(|_| one_row)
            .map(|page| self.controls(page, room, true, cx));
        let below = agent.as_ref().filter(|_| !one_row).map(|page| {
            // The words on its button need all of a narrow one.
            let row = row(CONTROLS).when(icons(room), |row| row.px(theme::ui(7.)));
            row.child(self.controls(page, room, false, cx))
        });
        div()
            .flex_none()
            .flex()
            .flex_col()
            .border_b_1()
            .border_color(theme::LINE)
            .when(address, |toolbar| {
                toolbar.child(
                    row(HEIGHT)
                        .children(self.history_buttons(cx))
                        .child(self.address_field(room, one_row && agent.is_some(), cx))
                        .children(beside),
                )
            })
            .children(below)
    }

    fn history_buttons(&self, cx: &mut Context<Self>) -> [Div; 3] {
        Travel::all(self.loads(cx)).map(|travel| {
            let input = match travel {
                Travel::Back => DriveInput::Back,
                Travel::Forward => DriveInput::Forward,
                Travel::Reload => DriveInput::Reload,
                Travel::Stop => DriveInput::Stop,
            };
            let label = travel.label();
            let id = self.travel_id(travel, cx);
            let button = travel
                .button(id.clone(), self.can_go(&input, cx))
                .tooltip(label)
                .on_click(cx.listener(move |view, click: &ClickEvent, window, cx| {
                    // The second press of a double click on Reload.
                    if input == DriveInput::Stop && click.click_count() > 1 {
                        return;
                    }
                    // Another tab can be on show since the last drawing.
                    if view.travel_id(travel, cx) == id {
                        view.travel(input.clone(), window, cx);
                    }
                }));
            div()
                .flex_none()
                .debug_selector(move || format!("toolbar-{label}"))
                .child(button)
        })
    }

    /// As [`Self::id_here`]. A press that began before the person sent the
    /// page somewhere neither reloads nor stops that.
    fn travel_id(&self, travel: Travel, cx: &gpui::App) -> SharedString {
        let page = self.agent().or(self.page.as_ref());
        let sent = page.map_or(0, |page| page.read(cx).loads.count);
        match travel {
            Travel::Back | Travel::Forward => self.id_here(travel.label(), cx),
            Travel::Reload | Travel::Stop => {
                self.id_here(&format!("{}-{sent}", travel.label()), cx)
            }
        }
    }

    /// The id of a button for the tab on show: a press that began on another
    /// one does nothing here.
    fn id_here(&self, name: &str, cx: &gpui::App) -> SharedString {
        let own = self.shown.as_ref().map(|tab| tab.0.as_str());
        match self.agent() {
            Some(page) => id_in(page, name, cx),
            None => format!("{name}-{}", own.unwrap_or_default()).into(),
        }
    }

    /// Whether the page on show loads, or was just sent somewhere.
    pub(super) fn loads(&self, cx: &gpui::App) -> bool {
        if let Some(page) = self.agent() {
            return page.read(cx).is_loading();
        }
        let page = self.page.as_ref().map(|page| page.read(cx));
        let asked = page.is_some_and(WatchWindow::is_asked_to_load);
        // A blank tab whose first load did not even start stays blank.
        let refused = page.is_some_and(|page| page.loads.error().is_some());
        let row = self.own.read(cx).frame().active();
        asked || self.leaving != Leaving::No && !refused || row.is_some_and(|row| row.loading)
    }

    /// The word beside the address.
    pub(super) fn load_state(&self, cx: &gpui::App) -> Option<&'static str> {
        let page = self.agent().or(self.page.as_ref());
        let failed = page.is_some_and(|page| {
            let page = page.read(cx);
            page.ended.is_some() || page.loads.error().is_some()
        });
        // Whoever sent the person's tab there: them, a link or its page.
        let own = self.own.read(cx).frame().active();
        let own_failed = own.is_some_and(|row| row.navigation_error.is_some());
        let failed = failed || self.agent().is_none() && own_failed;
        let loading = self.loads(cx);
        // A stop can come before a tab from the last time has its page.
        let own = self.shown.as_ref().filter(|_| self.agent().is_none());
        let unloaded = own.is_some_and(|tab| self.own.read(cx).unloaded(tab).is_some());
        let blank = self.shows_home(cx)
            || unloaded && !loading && !failed
            || (self.agent()).is_some_and(|page| page.read(cx).frame.is_none());
        match blank {
            true => None,
            false if loading => Some("Loading"),
            false if failed => Some("Failed"),
            false => Some("Loaded"),
        }
    }

    /// `shares`: the controls of an agent's tab are in the same row.
    fn address_field(&self, room: Pixels, shares: bool, cx: &mut Context<Self>) -> Div {
        let (url, watched) = match self.agent() {
            Some(page) => {
                let page = page.read(cx);
                (readable(page.address()).into(), !page.can_drive())
            }
            None => {
                let row = self.own.read(cx).frame().active();
                let row = row.filter(|_| !self.expecting && !self.shows_home(cx));
                let url = row.map(|row| row.url.clone().into());
                (url.unwrap_or_default(), false)
            }
        };
        let facts = AddressFacts {
            url,
            watched,
            load_state: self.load_state(cx),
            has_room: room >= theme::ui(SHORT_BELOW) && !shares,
            enabled: true,
        };
        self.address.update(cx, |view, _| view.show(facts));
        div()
            .debug_selector(|| "address".into())
            .relative()
            .flex_1()
            .min_w(theme::ui(if shares { 160. } else { 0. }))
            .child(self.address.clone())
            .child(self.guard_composition(cx))
            .children(self.suggestion_list(room < theme::ui(SHORT_BELOW), cx))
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

    /// Who has the agent's tab and what the person can do with it. `beside`
    /// the address it takes what it needs, else the whole row.
    fn controls(
        &self,
        page: &Entity<WatchWindow>,
        room: Pixels,
        beside: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let icons = icons(room);
        let view = page.read(cx);
        let (driving, ended) = (view.control.driving, view.ended.is_some());
        let status = view.status();
        // The words of an ended watch have the room of the buttons it lacks.
        let words = !icons || !view.is_live();
        let (icon, about) = status_mark(driving || view.annotating(), status);
        let status = div()
            // By its text: an open tooltip goes when that changes.
            .id(SharedString::from(format!("status-{about}")))
            .aria_label(about.clone())
            .map(|mark| match words {
                true => mark
                    .debug_selector(|| "status-words".to_owned())
                    .min_w_0()
                    .when(!beside, |words| words.flex_1())
                    .truncate()
                    .text_color(theme::FG_2)
                    .child(way_out(status)),
                false => mark
                    .debug_selector(|| "status".to_owned())
                    .flex_none()
                    .role(gpui::Role::Image)
                    .child(Icon::new(icon).size(theme::ui(18.))),
            })
            .tooltip(move |window, cx| hint(about.clone(), window, cx));
        let can_change = view.can_change_control();
        let server = view.link.server.as_ref().map(|on| on.name.clone());
        let chromium = view.chromium;
        let can_pick = view.can_pick(cx) && !view.annotating();
        let label = control_label(driving);
        // By what it does and in which tab: a press that began on something
        // else does nothing.
        let id = control_id(page, cx);
        let control = Button::new(id.clone())
            .debug_selector(|| "control".into())
            .outline()
            .small()
            .flex_none()
            .when(!words, |button| button.ml_auto())
            .label(label)
            .accessibility_label(label)
            .tooltip(format!("{label} ({CONTROL_KEYS})"))
            .disabled(!can_change)
            .on_click(cx.listener(move |view, _, window, cx| {
                // Either can have changed since the last drawing.
                let page = view.agent().filter(|page| control_id(page, cx) == id);
                if let Some(page) = page.cloned() {
                    page.update(cx, |page, cx| page.change_control(window, cx));
                }
            }));
        let record = Button::new(id_in(page, "pick-clip", cx))
            .debug_selector(|| "pick-clip".into())
            .ghost()
            .small()
            .icon(IconName::Video)
            .accessibility_label("Pick element to record")
            // The button wraps no tooltip, and the smallest window has no room
            // for this one in a line.
            .tooltip(if driving {
                "Hand back control before picking"
            } else {
                "Pick an element to record\nprivately for up to 60 seconds"
            })
            .disabled(!can_pick)
            .on_click({
                let page = page.clone();
                move |_, _, cx| page.update(cx, |page, cx| page.record(cx))
            });
        let notes = page.update(cx, |page, cx| {
            let annotate = (chromium && !ended).then(|| page.annotate_button(cx));
            let shows = chromium.then(|| page.notes_button(cx));
            (annotate, shows)
        });
        div()
            .debug_selector(|| "controls".into())
            .map(|controls| match beside {
                true => controls.flex_initial().min_w_0(),
                false => controls.flex_1().min_w_0(),
            })
            .flex()
            .items_center()
            .gap(theme::ui(GAP))
            .children(server.map(|name| server_mark(name, icons)))
            .child(status)
            .when(!ended, |controls| controls.child(control))
            .when(chromium && !ended, |controls| controls.child(record))
            .children(notes.0)
            .children(notes.1)
    }
}

fn id_in(page: &Entity<WatchWindow>, name: &str, cx: &gpui::App) -> SharedString {
    page.read(cx).id_here(name, page.entity_id())
}

fn control_label(driving: bool) -> &'static str {
    match driving {
        true => "Hand back",
        false => "Take control",
    }
}

fn control_id(page: &Entity<WatchWindow>, cx: &gpui::App) -> SharedString {
    id_in(page, control_label(page.read(cx).control.driving), cx)
}

/// The server the session is on, where it shows in every size of the window.
/// The name `gives_way` to the buttons beside it.
fn server_mark(name: String, gives_way: bool) -> impl IntoElement {
    let name = SharedString::from(name);
    let about = SharedString::from(format!("On the server {name}"));
    div()
        .id("server")
        .debug_selector(|| "server-mark".to_owned())
        .role(gpui::Role::Image)
        .aria_label(about.clone())
        .map(|mark| match gives_way {
            true => mark.flex_initial().min_w_0(),
            false => mark.flex_none(),
        })
        .max_w(relative(0.45))
        .pr(theme::ui(GAP))
        .flex()
        .items_center()
        .gap_1()
        .text_color(theme::FG_2)
        .tooltip(move |window, cx| hint(about.clone(), window, cx))
        .child(Icon::new(IconName::Server).flex_none().size(theme::ui(14.)))
        .child(div().min_w_0().truncate().child(name))
}

impl WatchWindow {
    /// The id of a toolbar button for the tab on show. `page` is this one.
    pub(super) fn id_here(&self, name: &str, page: EntityId) -> SharedString {
        format!("{name}-{page}-{}", self.tab.0).into()
    }

    /// The page shows, or what it asks.
    fn is_live(&self) -> bool {
        (self.frame.is_some() || self.control.dialog.is_some()) && self.ended.is_none()
    }

    fn can_change_control(&self) -> bool {
        self.is_live() && self.pending.is_none() && !self.annotating()
    }

    /// Who has the tab, or what is on its way there.
    fn status(&self) -> &'static str {
        match &self.pending {
            _ if self.ended.is_some() => "Watch ended",
            _ if !self.is_live() => "Connecting…",
            Some(Pending::Answer) => "Answering the page dialog…",
            Some(Pending::HandBack) => "Handing back…",
            Some(Pending::TakeControl) => "Taking control…",
            None if self.control.opening => "Opening the page…",
            None => (self.annotating_status()).unwrap_or(holder(self.control.driving)),
        }
    }
}

/// Who has control of the tab.
fn holder(driving: bool) -> &'static str {
    if driving {
        "Human control"
    } else {
        "Agent control"
    }
}

/// `status`, with the keys that hand back while Tab stays in the page.
fn way_out(status: &'static str) -> SharedString {
    if status == holder(true) {
        format!("{status} · {CONTROL_KEYS} hands back").into()
    } else {
        status.into()
    }
}

/// The icon for who has control and what it says, with `status` when that
/// tells of something else.
fn status_mark(driving: bool, status: &str) -> (IconName, SharedString) {
    let holder = holder(driving);
    let icon = if driving {
        IconName::User
    } else {
        IconName::Bot
    };
    if status == holder {
        (icon, way_out(holder))
    } else {
        (icon, format!("{holder}. {status}").into())
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use gpui::{Modifiers, TestAppContext, VisualTestContext, px};

    use super::super::tests::{asked, watching};
    use super::*;

    #[gpui::test]
    fn the_smallest_window_says_who_has_control(cx: &mut TestAppContext) {
        let (view, cx) = watching(cx);
        for driving in [false, true] {
            view.update_in(cx, |view, window, cx| {
                view.chromium = true;
                view.update_control(asked(driving), window);
                cx.notify();
            });
            cx.run_until_parked();
            let status = cx.debug_bounds("status").unwrap();
            assert!(status.size.width >= theme::ui(18.), "{status:?}");
            assert!(status.right() <= px(420.), "{status:?}");
        }
        cx.update(|_, cx| theme::set_interface_size(100, cx));
        cx.run_until_parked();
        assert!(cx.debug_bounds("status").is_none(), "in words");
        assert!(cx.debug_bounds("status-words").is_some());
    }

    #[test]
    fn the_icon_names_who_has_control_whatever_the_tab_does() {
        let text = |driving, status| status_mark(driving, status).1;
        let driving = "Human control · Ctrl+Alt+H hands back";
        assert_eq!(text(true, "Human control"), driving);
        assert_eq!(text(false, "Agent control"), "Agent control");
        let opening = text(true, "Opening the page…");
        assert_eq!(opening, "Human control. Opening the page…");
    }

    #[gpui::test]
    fn an_open_tooltip_never_names_who_had_control_before(cx: &mut TestAppContext) {
        let (view, cx) = watching(cx);
        let control = |cx: &mut VisualTestContext, driving| {
            view.update_in(cx, |view, window, cx| {
                view.update_control(asked(driving), window);
                cx.notify();
            });
            cx.run_until_parked();
        };
        control(cx, false);
        let icon = cx.debug_bounds("status").unwrap().center();
        cx.simulate_mouse_move(icon, None, Modifiers::none());
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        assert!(cx.debug_bounds("hint").is_some());
        control(cx, true);
        assert!(cx.debug_bounds("hint").is_none());
    }

    /// In a window of any size at any interface size.
    #[gpui::test]
    fn every_control_of_an_agents_tab_is_in_the_window(cx: &mut TestAppContext) {
        let (view, cx) = watching(cx);
        view.update_in(cx, |view, window, cx| {
            view.chromium = true;
            view.update_control(asked(true), window);
            cx.notify();
        });
        for percent in crate::INTERFACE_SIZES {
            cx.update(|_, cx| theme::set_interface_size(percent, cx));
            for (width, height) in [(420., 260.), (700., 450.), (960., 650.), (1400., 900.)] {
                cx.simulate_resize(gpui::size(px(width), px(height)));
                cx.run_until_parked();
                let case = format!("{percent}% {width}");
                for part in [
                    "toolbar-Back",
                    "toolbar-Reload",
                    "address",
                    "control",
                    "pick-clip",
                    "annotate",
                    "toggle-notes",
                ] {
                    let bounds = cx.debug_bounds(part).expect(part);
                    assert!(bounds.right() <= px(width), "{part} {case}: {bounds:?}");
                    // Two states with one icon would look the same.
                    let words = part != "control" || bounds.size.width > theme::ui(50.);
                    assert!(words, "{part} {case}: {bounds:?}");
                    let least = match part {
                        "address" => px(80.),
                        _ => theme::ui(19.),
                    };
                    assert!(bounds.size.width >= least, "{part} {case}: {bounds:?}");
                }
            }
        }
    }
}
