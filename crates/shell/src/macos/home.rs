use super::{Command, DevServers, Shell, theme};
use gpui::{App, Context, Window, div, prelude::*, px};

#[derive(Default)]
pub(super) struct Home {
    previous: Option<super::Tab>,
    pub selected: Option<String>,
    pub opening: bool,
}

struct Tile {
    title: String,
    url: String,
    up: bool,
    worktree: Option<String>,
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
        if self.home.is_none() {
            self.send(Command::Discover, cx);
        }
        self.home = Some(Home {
            previous,
            ..Home::default()
        });
        self.sync_address(None, true, window, cx);
        self.focus_address(window, cx);
        cx.notify();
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

    fn tiles(&self, cx: &App) -> Vec<Tile> {
        let DevServers::Available(projects) = self.frame.dev_servers() else {
            return Vec::new();
        };
        let query = self.address.read(cx).value().trim().to_lowercase();
        let mut tiles = Vec::new();
        for project in projects {
            for server in &project.servers {
                let title = self
                    .frame
                    .tabs()
                    .iter()
                    .find(|tab| {
                        !tab.loading
                            && tab.navigation_error.is_none()
                            && tab.url.trim_end_matches('/') == server.url.trim_end_matches('/')
                            && !tab.title.trim().is_empty()
                    })
                    .map_or(server.label.as_str(), |tab| &tab.title);
                if [
                    title,
                    &server.label,
                    &server.url,
                    project.project.as_deref().unwrap_or_default(),
                ]
                .iter()
                .any(|text| text.to_lowercase().contains(&query))
                {
                    tiles.push(Tile {
                        title: title.to_owned(),
                        url: server.url.clone(),
                        up: server.up,
                        worktree: server.reported_worktree.clone(),
                    });
                }
            }
        }
        tiles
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
        if self.address_suggestions.is_visible() {
            return false;
        }
        let rows: Vec<_> = self.tiles(cx).into_iter().filter(|tile| tile.up).collect();
        let Some(last) = rows.len().checked_sub(1) else {
            return false;
        };
        let home = self.home.as_mut().unwrap();
        let selected = rows
            .iter()
            .position(|tile| Some(&tile.url) == home.selected.as_ref());
        let next = if key == "down" {
            selected.map_or(0, |i| (i + 1).min(last))
        } else {
            selected.map_or(last, |i| i.saturating_sub(1))
        };
        home.selected = Some(rows[next].url.clone());
        self.dismiss_address_suggestions(cx);
        cx.notify();
        true
    }

    pub(super) fn open_tile(&mut self, url: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.home_visible() && self.tiles(cx).iter().any(|tile| tile.up && tile.url == url) {
            self.submit_address_url(url.to_owned(), url, window, cx);
        }
    }

    pub(super) fn home_page(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let panel = div()
            .id("home")
            .size_full()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .p_5()
            .gap_4()
            .child(div().text_lg().child("Local dev servers"));
        let tiles = self.tiles(cx);
        match self.frame.dev_servers() {
            DevServers::Loading => return panel.child("Looking for local dev servers…"),
            DevServers::Unavailable => return panel.child("Local dev servers are unavailable."),
            DevServers::Available(projects) if projects.is_empty() => {
                return panel.child("No local dev servers found.");
            }
            _ if tiles.is_empty() => return panel.child("No matching local sites."),
            _ => {}
        }
        let selected = self.home.as_ref().and_then(|home| home.selected.as_ref());
        panel.child(
            div()
                .flex()
                .flex_wrap()
                .gap_3()
                .children(tiles.into_iter().enumerate().map(|(i, tile)| {
                    let active = Some(&tile.url) == selected;
                    div()
                        .id(("local-site", i))
                        .w(px(250.))
                        .max_w_full()
                        .p_3()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .rounded(theme::RADIUS_MD)
                        .border_1()
                        .border_color(if active { theme::INFO } else { theme::LINE })
                        .bg(if active {
                            theme::SURFACE_2
                        } else {
                            theme::SURFACE
                        })
                        .child(div().truncate().child(tile.title))
                        .child(
                            div()
                                .truncate()
                                .text_size(theme::TEXT_SM)
                                .text_color(theme::FG_2)
                                .child(tile.url.clone()),
                        )
                        .when_some(tile.worktree, |card, path| {
                            card.child(
                                div()
                                    .truncate()
                                    .text_size(theme::TEXT_XS)
                                    .text_color(theme::FG_3)
                                    .child(format!("Reported worktree: {path}")),
                            )
                        })
                        .child(
                            div()
                                .text_size(theme::TEXT_XS)
                                .text_color(if tile.up {
                                    theme::POSITIVE
                                } else {
                                    theme::FG_3
                                })
                                .child(if tile.up { "Available" } else { "Offline" }),
                        )
                        .when(tile.up && self.can_act(), |card| {
                            card.cursor_pointer()
                                .hover(|card| card.bg(theme::SURFACE_2))
                                .on_click(cx.listener(move |shell, _, window, cx| {
                                    shell.open_tile(&tile.url, window, cx)
                                }))
                        })
                })),
        )
    }
}
