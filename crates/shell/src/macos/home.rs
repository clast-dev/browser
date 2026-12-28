//! Home in the Mac window: when the shared start page shows, what it lists,
//! and where its choices go.

use std::path::Path;

use gpui::{Context, Entity, Subscription, Window, prelude::*};

use super::{Command, Shell, load_error};
use crate::ui::home::{HomeEvent, HomeView};

pub(super) struct HomeUi {
    pub(super) view: Entity<HomeView>,
    _events: Subscription,
}

impl HomeUi {
    pub(super) fn load(dir: Option<&Path>, window: &mut Window, cx: &mut Context<Shell>) -> Self {
        let view = cx.new(|_| HomeView::new(dir));
        let events = cx.subscribe_in(&view, window, |shell, _, event, window, cx| match event {
            HomeEvent::Open(url) => shell.open_tile(url, window, cx),
            HomeEvent::Layout { layout, changed } => {
                if *changed
                    && let Some(dir) = &shell.preferences
                    && let Err(error) = layout.save(dir)
                {
                    shell.error = Some(format!("Could not save the Home layout: {error}"));
                    cx.notify();
                }
                shell
                    .address_ui
                    .view
                    .update(cx, |view, cx| view.focus(false, window, cx));
            }
        });
        Self {
            view,
            _events: events,
        }
    }
}

#[derive(Default)]
pub(super) struct Home {
    previous: Option<super::Tab>,
    pub opening: bool,
}

impl Shell {
    pub fn home_visible(&self) -> bool {
        self.home.is_some()
            && !self.settings_open()
            && !self.history_open()
            && self.watched().is_none()
    }

    pub(super) fn show_home(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_act() || self.home.as_ref().is_some_and(|home| home.opening) {
            return;
        }
        self.settings = None;
        self.history = None;
        self.close_viewer(window, cx);
        let previous = self
            .personal_tab()
            .cloned()
            .or_else(|| self.home.as_ref()?.previous.clone());
        self.stop_watching(cx);
        self.start_home(previous, cx);
        self.sync_address(None, true, window, cx);
        self.focus_address(window, cx);
        cx.notify();
    }

    /// Home starts over: nothing is selected, and the list is read again.
    /// `previous` is the Chromium tab Escape goes back to.
    pub(super) fn start_home(&mut self, previous: Option<super::Tab>, cx: &mut Context<Self>) {
        self.send(Command::Discover, cx);
        self.home = Some(Home {
            previous,
            opening: false,
        });
        self.home_ui
            .view
            .update(cx, |view, cx| view.clear_selected(cx));
    }

    pub(super) fn leave_home(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(tab) = self.home.as_ref().and_then(|home| home.previous.clone())
            && self.personal.tabs.iter().any(|page| page.tab == tab)
        {
            self.select_personal(tab, window, cx);
            return;
        }
        if self.frame.active().is_some() && self.home.take().is_some() {
            self.sync_address(self.frame.active().cloned().as_ref(), true, window, cx);
            self.focus_page(window, cx);
            cx.notify();
        }
    }

    /// Gives the start page what only the window knows. The view keeps what
    /// it last got, so this goes before each question to it.
    pub(super) fn sync_home(&self, cx: &mut Context<Self>) {
        let query = self.address_ui.view.read(cx).text(cx);
        let acts = self.can_act();
        let title = |url: &str| {
            let url = url.trim_end_matches('/');
            let tab = self.frame.tabs().iter().find(|tab| {
                !tab.loading
                    && load_error(tab).is_none()
                    && tab.url.trim_end_matches('/') == url
                    && !tab.title.trim().is_empty()
            });
            tab.map(|tab| tab.title.as_str())
        };
        self.home_ui.view.update(cx, |view, cx| {
            view.show(self.frame.dev_servers(), title, &query, acts, cx);
        });
    }

    /// The site the arrow keys chose on the page Home shows.
    pub(super) fn selected_site(&self, cx: &gpui::App) -> Option<String> {
        self.home.as_ref()?;
        self.home_ui.view.read(cx).selected().map(str::to_owned)
    }

    pub(super) fn home_key(
        &mut self,
        key: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.home_visible() {
            return false;
        }
        if key == "escape" {
            self.leave_home(window, cx);
            return !self.home_visible();
        }
        if self.address_suggestions_visible(cx) {
            return false;
        }
        self.sync_home(cx);
        let view = self.home_ui.view.clone();
        if !view.update(cx, |view, cx| view.step(key == "down", cx)) {
            return false;
        }
        self.dismiss_address_suggestions(cx);
        cx.notify();
        true
    }

    pub(super) fn open_tile(&mut self, url: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.sync_home(cx);
        if self.home_visible() && self.home_ui.view.read(cx).opens(url) {
            self.submit_address_url(url.to_owned(), url, window, cx);
        }
    }
}
