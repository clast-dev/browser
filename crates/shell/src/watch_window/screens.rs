//! Settings, History and Usage in the window's frame. Each has the place of the
//! toolbar and the page area until it closes, and the person is back where they
//! were.
//!
//! Below a screen the window rests at the start page: it drives no tab that
//! nobody sees, and the way back is the one to any tab.

use clast_browser_sdk::Tab;
use gpui::{
    AnyElement, Context, Entity, EventEmitter, Focusable as _, KeyDownEvent, SharedString,
    Subscription, Window, prelude::*,
};

use super::browser_window::{BrowserWindow, Showing};
use super::history::HistoryScreen;
use super::leave::Target;
use super::settings::SettingsScreen;
use super::usage::UsageScreen;
use crate::address_prefix::Prefix;
use crate::ui::sidebar::OpenScreen;

pub(super) enum Screen {
    Settings(Entity<SettingsScreen>),
    History(Entity<HistoryScreen>),
    Usage(Entity<UsageScreen>),
}

/// The person closes the screen.
pub(super) struct Closed;

/// The screen on show.
pub(super) struct Open {
    pub screen: Screen,
    /// Where it goes back to.
    back: Target,
    typed: Option<Typed>,
    _closes: Subscription,
}

/// What the person typed for the address and did not send.
struct Typed {
    prefix: Option<Prefix>,
    text: SharedString,
    /// The tab it was for. Without one it was for the start page.
    tab: Option<Tab>,
    /// It was for a tab still on its way.
    expecting: bool,
}

impl Open {
    fn new<V: EventEmitter<Closed>>(
        view: Entity<V>,
        screen: fn(Entity<V>) -> Screen,
        (back, typed): (Target, Option<Typed>),
        window: &Window,
        cx: &mut Context<BrowserWindow>,
    ) -> Self {
        let closes = cx.subscribe_in(&view, window, |frame, _, _: &Closed, window, cx| {
            frame.close_screen(window, cx);
        });
        Self {
            screen: screen(view),
            back,
            typed,
            _closes: closes,
        }
    }

    pub fn focus(&self, window: &mut Window, cx: &mut gpui::App) {
        let focus = match &self.screen {
            Screen::Settings(view) => view.focus_handle(cx),
            Screen::History(view) => view.focus_handle(cx),
            Screen::Usage(view) => view.focus_handle(cx),
        };
        focus.focus(window, cx);
    }

    pub fn view(&self) -> AnyElement {
        match &self.screen {
            Screen::Settings(view) => view.clone().into_any_element(),
            Screen::History(view) => view.clone().into_any_element(),
            Screen::Usage(view) => view.clone().into_any_element(),
        }
    }

    /// What the sidebar has to show of it.
    pub fn in_sidebar(&self, cx: &gpui::App) -> OpenScreen {
        match &self.screen {
            Screen::Settings(view) => OpenScreen::Settings {
                sections: view.read(cx).sections(),
                back: back_label(&self.back),
            },
            Screen::History(_) => OpenScreen::History,
            Screen::Usage(_) => OpenScreen::Usage,
        }
    }

    /// Whether asking for `target` closes it, as its button and its keys do.
    fn is(&self, target: &Target) -> bool {
        matches!(
            (&self.screen, target),
            (Screen::Settings(_), Target::Settings(None))
                | (Screen::History(_), Target::History { .. })
                | (Screen::Usage(_), Target::Usage)
        )
    }
}

fn back_label(back: &Target) -> &'static str {
    match back {
        Target::Tab(..) => "Back to the agent's tab",
        Target::OwnTabs | Target::OwnTab(_) => "Back to your tabs",
        _ => "Back to the start page",
    }
}

impl BrowserWindow {
    /// Whether the screen on show lets the person go. Settings first saves what
    /// they typed, and stays once when that is refused.
    pub(super) fn screen_lets_go(&self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        match self.screen.as_ref().map(|open| &open.screen) {
            Some(Screen::Settings(view)) => view
                .clone()
                .update(cx, |view, cx| view.save_typed(window, cx)),
            _ => true,
        }
    }

    /// Shows the screen that `target` names, or closes it if it is on show.
    pub(super) fn show_screen(
        &mut self,
        target: &Target,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.screen.as_ref().is_some_and(|open| open.is(target)) {
            return self.close_screen(window, cx);
        }
        let dir = self.endpoint.state_dir.clone();
        // A service reached without its files has no settings to change here.
        if matches!(target, Target::Settings(_)) && dir.is_none() {
            return;
        }
        // From another screen, the way back is that one's.
        let way = match self.screen.take() {
            Some(open) => (open.back, open.typed),
            None => (self.way_back(cx), self.typed(window, cx)),
        };
        self.leave(window, cx);
        // A press on one of its suggestions can end before the next drawing.
        self.address.update(cx, |address, cx| address.reset(cx));
        let (endpoint, tasks) = (self.endpoint.clone(), self.tasks.clone());
        let label = back_label(&way.0);
        let open = match target {
            Target::Settings(entry) => {
                let dir = dir.expect("checked above");
                let view = cx.new(|cx| {
                    SettingsScreen::new(endpoint, dir, &tasks, label, *entry, window, cx)
                });
                Open::new(view, Screen::Settings, way, window, cx)
            }
            Target::History { by_keys } => {
                let view =
                    cx.new(|cx| HistoryScreen::new(endpoint, &tasks, label, *by_keys, window, cx));
                Open::new(view, Screen::History, way, window, cx)
            }
            Target::Usage => {
                let view = cx.new(|cx| UsageScreen::new(endpoint, &tasks, window, cx));
                Open::new(view, Screen::Usage, way, window, cx)
            }
            _ => unreachable!("no screen"),
        };
        self.screen = Some(open);
        cx.notify();
    }

    pub(super) fn close_screen(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Open { back, typed, .. }) = self.screen.take() else {
            return;
        };
        let own = self.own.read(cx);
        let on_show = |tab: &Tab| own.frame().active().is_some_and(|row| row.tab == *tab);
        let is_open = |tab: &Tab| own.frame().tabs().iter().any(|row| row.tab == *tab);
        let back = match back {
            Target::OwnTab(tab) => Target::OwnTab(own.current(&tab)),
            back => back,
        };
        let back = match back {
            Target::OwnTab(tab) if own.is_reopening() && own.is_saved(&tab) => Target::OwnTab(tab),
            // The person's tabs may have ended since, and coming back makes no
            // new workspace.
            Target::OwnTabs | Target::OwnTab(_) if !own.has_tabs() => Target::Home,
            Target::OwnTab(tab) if on_show(&tab) || own.is_closing(&tab) || !is_open(&tab) => {
                Target::OwnTabs
            }
            back => back,
        };
        let arrival = own.arrival().cloned();
        self.go_to(back, window, cx);
        let Some(typed) = typed else { return };
        let tab = match arrival {
            // The one it was for, unless that did not open.
            Some(Some(tab)) if typed.expecting => Some(tab),
            _ => typed.tab.map(|tab| self.own.read(cx).current(&tab)),
        };
        // Another tab has an address of its own.
        let comes = match &self.wanted {
            Some(wanted) => tab.as_ref() == Some(wanted),
            None => self.expecting && typed.expecting || self.shown.is_none() || self.shown == tab,
        };
        if !comes {
            return;
        }
        self.drafted = self.wanted.clone();
        if let Some(prefix) = typed.prefix {
            (self.address).update(cx, |view, cx| view.accept_prefix(prefix, window, cx));
        }
        let input = self.address.read(cx).input().clone();
        input.update(cx, |input, cx| input.set_value(typed.text, window, cx));
        self.focus_address(false, window, cx);
        // It narrows the list of sites.
        self.sync_home(cx);
    }

    fn way_back(&self, cx: &gpui::App) -> Target {
        match &self.showing {
            Showing::Home => Target::Home,
            // A page can bring up another one meanwhile.
            Showing::Own => match self.wanted.as_ref().or(self.shown.as_ref()) {
                Some(tab) if !self.expecting => Target::OwnTab(tab.clone()),
                _ => Target::OwnTabs,
            },
            Showing::Agent(page) => {
                let page = page.read(cx);
                Target::Tab(page.link.clone().into(), page.tab.clone())
            }
        }
    }

    fn typed(&self, window: &mut Window, cx: &mut Context<Self>) -> Option<Typed> {
        // What an input method composes stays as it is.
        (self.address).update(cx, |address, cx| address.settle(window, cx));
        let address = self.address.read(cx);
        let (prefix, text) = (address.prefix().cloned(), address.text(cx));
        // For an agent's tab it goes as soon as the keys are elsewhere.
        let kept = self.agent().is_none() && address.is_edited(cx);
        (kept && (prefix.is_some() || !text.is_empty())).then(|| Typed {
            prefix,
            text,
            // One on its way back is not on show yet.
            tab: (self.drafted.as_ref().or(self.shown.as_ref()))
                .or(self.wanted.as_ref())
                .cloned(),
            expecting: self.expecting,
        })
    }

    /// The keys that nothing in the screen or beside it took.
    pub(super) fn key_for_screen(
        &self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self.screen.as_ref().map(|open| &open.screen) {
            Some(Screen::Settings(view)) => {
                (view.clone()).update(cx, |view, cx| view.key_down(event, window, cx));
            }
            Some(Screen::Usage(view)) => view.clone().update(cx, |_, cx| {
                UsageScreen::key_down(event, cx);
            }),
            Some(Screen::History(view)) => view.clone().update(cx, |_, cx| {
                HistoryScreen::key_down(event, cx);
            }),
            None => {}
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::path::Path;

    use clast_browser_sdk::Endpoint;
    use gpui::{AnyWindowHandle, Keystroke, TestAppContext, VisualTestContext};
    use gpui_component::Root;

    use super::*;

    pub fn endpoint(state: &Path) -> Endpoint {
        Endpoint {
            socket: state.join("none"),
            state_dir: Some(state.to_owned()),
            token: None,
            host_token: None,
        }
    }

    /// The start page of a window whose service never answers: nothing drives
    /// the runtime.
    pub fn start_page(cx: &mut TestAppContext, state: &Path) -> AnyWindowHandle {
        cx.update(crate::ui::init);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let endpoint = endpoint(state);
        let svg = cx.update(|cx| cx.svg_renderer());
        let window = cx.add_window(|window, cx| {
            let tasks = runtime.handle().clone();
            let view = cx.new(|cx| BrowserWindow::new(endpoint, tasks, svg, None, window, cx));
            Root::new(view, window, cx)
        });
        // Its handle outlives this function.
        std::mem::forget(runtime);
        window.into()
    }

    pub fn press(cx: &mut VisualTestContext, keys: &'static str, is_held: bool) {
        cx.simulate_event(KeyDownEvent {
            keystroke: Keystroke::parse(keys).unwrap(),
            is_held,
            prefer_character_input: false,
        });
        cx.run_until_parked();
    }
}
