use super::{Command, DevServers, Shell, load_error, theme};
use gpui::{App, Context, Window, div, prelude::*};
use gpui_component::{
    Selectable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
};
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Layout {
    Grid,
    List,
}

impl Layout {
    const FILE: &str = "shell-home-layout";

    pub(super) fn load(dir: Option<&Path>) -> Self {
        match dir.and_then(|dir| std::fs::read_to_string(dir.join(Self::FILE)).ok()) {
            Some(value) if value.trim() == "list" => Self::List,
            _ => Self::Grid,
        }
    }

    fn save(self, dir: &Path) -> std::io::Result<()> {
        let value = match self {
            Self::Grid => "grid\n",
            Self::List => "list\n",
        };
        std::fs::write(dir.join(Self::FILE), value)
    }
}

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
        self.send(Command::Discover, cx);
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
                            && load_error(tab).is_none()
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

    pub(super) fn choose_layout(
        &mut self,
        layout: Layout,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.home_layout != layout {
            self.home_layout = layout;
            if let Some(dir) = &self.preferences
                && let Err(error) = layout.save(dir)
            {
                self.error = Some(format!("Could not save the Home layout: {error}"));
            }
            cx.notify();
        }
        self.address.update(cx, |state, cx| state.focus(window, cx));
    }

    pub(super) fn home_page(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let list = self.home_layout == Layout::List;
        let option = |layout, label: &'static str| {
            Button::new(label)
                .small()
                .ghost()
                .tab_stop(true)
                .selected(self.home_layout == layout)
                .label(label)
                .on_click(cx.listener(move |shell, _, window, cx| {
                    shell.choose_layout(layout, window, cx);
                }))
        };
        let panel = div()
            .id("home")
            .size_full()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .p_5()
            .gap_4()
            .child(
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
                    .child(option(Layout::List, "List")),
            );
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
        let worktree_column = list && tiles.iter().any(|tile| tile.worktree.is_some());
        panel.child(
            div()
                .flex()
                .when(list, |rows| rows.flex_col().gap_1())
                .when(!list, |rows| rows.flex_wrap().gap_3())
                .children(tiles.into_iter().enumerate().map(|(i, tile)| {
                    let active = Some(&tile.url) == selected;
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
                                .child(tile.title),
                        )
                        .child(
                            div()
                                .when(list, |url| url.flex_1())
                                .debug_selector(move || format!("home-url-{i}"))
                                .truncate()
                                .text_size(theme::ui(theme::TEXT_SM))
                                .text_color(theme::FG_2)
                                .child(tile.url.clone()),
                        )
                        .when(worktree_column || tile.worktree.is_some(), |card| {
                            card.child(
                                div()
                                    .when(list, |path| path.flex_1())
                                    .truncate()
                                    .text_size(theme::ui(theme::TEXT_XS))
                                    .text_color(theme::FG_3)
                                    .children(
                                        tile.worktree
                                            .map(|path| format!("Reported worktree: {path}")),
                                    ),
                            )
                        })
                        .child(
                            div()
                                .flex_none()
                                .when(list, |status| status.w(theme::ui(64.)).text_right())
                                .text_size(theme::ui(theme::TEXT_XS))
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

#[cfg(test)]
mod tests {
    use super::Layout;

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
}
