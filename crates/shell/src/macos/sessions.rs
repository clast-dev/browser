//! The sidebar's Browser sessions section: the service's session list for
//! the person, with End, Undo and Revive.

use std::rc::Rc;

use clast_browser_avatar::{GRID, Ink, Shape};
use clast_browser_sdk::{AgentMark, Endpoint, SessionInfo, Stats, Tab};
use gpui::{Context, SharedString, div, prelude::*};
use gpui_component::{
    ActiveTheme as _, Disableable as _, Icon, Selectable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
};
use gpui_kit_assets::IconName;
use tokio::sync::mpsc;

use super::menu_bar::Banners;
use super::sidebar_hint::{self, Place, hinted};
use super::{Action, Command, Shell, Update, engine_host, theme};
use crate::TabCommand;
use crate::alerts::{self, Reveal, Target};
use crate::sessions::{self, Ended, Row, UNDO_FOR};

/// The most the open section takes from the tab list.
const LIST_HEIGHT: f32 = 220.;

/// Avatar sizes; smaller places keep the color and glyph chip (#20).
const ROW_AVATAR: f32 = 24.;

pub(super) enum SessionCommand {
    /// Read the list again.
    Refresh,
    /// Read what the browser and each session cost.
    Stats,
    End(String),
    /// Ends a project's own space, with its logins and tabs; the person
    /// confirmed it.
    DeleteSpace(String),
    CancelEnd(String),
    Revive(String),
}

impl SessionCommand {
    /// Runs a session action and sends the new list; false means the UI closed.
    pub(super) async fn run(self, endpoint: &Endpoint, updates: &mpsc::Sender<Update>) -> bool {
        match self {
            Self::Refresh | Self::Stats => {}
            Self::End(id) => {
                let _ = endpoint.end_session(&id).await;
            }
            Self::DeleteSpace(id) => {
                if let Err(error) = endpoint.delete_space(&id).await {
                    let _ = updates
                        .send(Update::DeleteFailed(id, error.to_string()))
                        .await;
                }
            }
            Self::CancelEnd(id) => {
                if let Err(error) = endpoint.cancel_end(&id).await {
                    let _ = updates
                        .send(Update::UndoFailed(id, error.to_string()))
                        .await;
                }
            }
            // A space's answer waits until this app hosts it.
            Self::Revive(id) => {
                let (endpoint, updates) = (endpoint.clone(), updates.clone());
                tokio::spawn(async move {
                    let error = endpoint
                        .revive_session(&id)
                        .await
                        .err()
                        .map(|e| e.to_string());
                    let _ = updates.send(Update::Revived(id, error)).await;
                    let sessions = endpoint.list_sessions().await.ok();
                    let _ = updates.send(Update::Sessions(sessions)).await;
                });
                return true;
            }
        }
        let sessions = endpoint.list_sessions().await.ok();
        updates.send(Update::Sessions(sessions)).await.is_ok()
    }
}

#[derive(Default)]
pub(super) struct SessionsUi {
    pub(super) open: bool,
    /// The last list the service gave; `None` until one arrives or when it
    /// did not answer.
    pub(super) list: Option<Vec<SessionInfo>>,
    pub(super) ended: Ended,
    /// Shared by the sessions section and the toolbar details.
    pub(super) stats: Option<Rc<Stats>>,
    /// The space whose delete waits for the person's confirmation.
    pub(super) deleting: Option<String>,
    /// The space's tab to show, with its banner, once this app hosts it.
    pub(super) waking: Option<(String, Tab, String)>,
    /// Sessions whose revive the service has not answered: one at a time,
    /// so an earlier one's failure never ends a later pick.
    pub(super) reviving: Vec<String>,
    /// The end the service was last asked to take back, and until when Undo
    /// can: offered again when it refuses.
    pub(super) undoing: Option<(String, u64)>,
}

pub(super) use crate::sessions::unix_ms;

impl Shell {
    pub fn toggle_sessions(&mut self, cx: &mut Context<Self>) {
        self.sessions.open = !self.sessions.open;
        self.refresh_sessions();
        if let Some(dir) = &self.preferences
            && let Err(error) = sessions::save_section_open(dir, self.sessions.open)
        {
            self.error = Some(format!("Could not save the sessions section: {error}"));
        }
        cx.notify();
    }

    pub(super) fn set_sessions(
        &mut self,
        mut list: Option<Vec<SessionInfo>>,
        cx: &mut Context<Self>,
    ) {
        if let Some(list) = &mut list {
            // The tab has its own row.
            list.retain(|s| !self.personal.workspaces.contains(&s.id));
        }
        self.sessions.list = list;
        // A shown backstage tab the session no longer has is closed.
        if let (Some(showing), Some(list)) = (&self.showing, &self.sessions.list)
            && !list
                .iter()
                .any(|s| s.id == showing.session && s.open_tabs.contains(&showing.tab.0))
        {
            self.stop_showing();
        }
        self.expire_ended();
        self.try_reveal(cx);
        cx.notify();
    }

    /// Shows what a request for the person is about (#11): its headless
    /// tab live, its tab in this window, or its session's row when the tab
    /// is gone. Waits for a session list read after the click: the last one
    /// can be up to [`sessions::POLL_EVERY`] old and miss a new tab. A
    /// window that is not connected yet reads one once it is.
    pub fn reveal_request(&mut self, session: String, target: Target, _cx: &mut Context<Self>) {
        self.reveal = Some((session, target));
        self.refresh_sessions();
    }

    fn try_reveal(&mut self, cx: &mut Context<Self>) {
        if !self.connected || self.sessions.list.is_none() {
            return;
        }
        let Some((session, target)) = self.reveal.take() else {
            return;
        };
        let listed = self.sessions.list.as_deref().unwrap_or_default();
        // An ended request's tab is unknown: its session's row opens.
        let tab = alerts::tab_of(listed, &session, &target).unwrap_or_default();
        let own_tab = |tab: &str| self.frame.tabs().iter().any(|t| t.tab.0 == tab);
        let own = self
            .workspace
            .as_deref()
            .map(|id| (id, &own_tab as &dyn Fn(&str) -> bool));
        let target = alerts::reveal(listed, &session, &tab, own);
        self.settings = None;
        self.history = None;
        match target {
            Reveal::Watch(banner) => self.watch_tab(session, Tab(tab), banner, cx),
            Reveal::Select => {
                self.stop_watching(cx);
                self.send(Action::Tab(TabCommand::Select(Tab(tab))), cx);
            }
            Reveal::Row => {
                if self.sidebar_collapsed {
                    self.toggle_sidebar(cx);
                }
                if !self.sessions.open {
                    self.toggle_sessions(cx);
                }
            }
        }
        cx.notify();
    }

    /// One line per request for the person while notifications are
    /// unavailable, each with Show; nothing when there is none.
    pub(super) fn request_banners(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let alerts: Vec<_> = cx
            .try_global::<Banners>()?
            .0
            .iter()
            .filter(|alert| !alert.one_off() || self.workspace.as_ref() == Some(&alert.session))
            .cloned()
            .collect();
        if alerts.is_empty() {
            return None;
        }
        let theme = cx.theme().clone();
        Some(
            div()
                .flex()
                .flex_col()
                .flex_shrink_0()
                .children(alerts.into_iter().map(|alert| {
                    let (id, one_off) = (alert.id(), alert.one_off());
                    let target = alerts::notification_target(&id)
                        .map(|(session, target)| (session.to_owned(), target));
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .px_4()
                        .py_2()
                        .border_b_1()
                        .border_color(theme.border)
                        .bg(theme.muted)
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .child(alert.text.clone()),
                        )
                        .child(
                            Button::new(SharedString::from(format!("show-{id}")))
                                .small()
                                .label("Show")
                                .flex_shrink_0()
                                .on_click(cx.listener(move |shell, _, _, cx| {
                                    if one_off {
                                        cx.global_mut::<Banners>()
                                            .0
                                            .retain(|alert| alert.id() != id);
                                        cx.notify();
                                    }
                                    if let Some((session, target)) = target.clone() {
                                        shell.reveal_request(session, target, cx);
                                    }
                                })),
                        )
                })),
        )
    }

    /// Asks the service for the list now, and for stats while the section
    /// shows them.
    pub(super) fn refresh_sessions(&self) {
        if self.connected {
            let _ = self.actions.try_send(SessionCommand::Refresh.into());
            if self.sessions.open || self.usage.open {
                let _ = self.actions.try_send(SessionCommand::Stats.into());
            }
        }
    }

    /// Whether session `id` is a project's own space (#21).
    pub(super) fn is_space(&self, id: &str) -> bool {
        let listed = self.sessions.list.as_deref().unwrap_or_default();
        listed.iter().any(|s| s.id == id && s.space.is_some())
    }

    /// Hides the row and offers Undo until the service's grace runs out. A
    /// project's own space asks first ([`Shell::delete_space`]).
    pub fn end_session(&mut self, id: String, cx: &mut Context<Self>) {
        if self.is_space(&id) {
            self.sessions.deleting = Some(id);
            cx.notify();
            return;
        }
        self.end_with(SessionCommand::End(id.clone()), &id, cx);
    }

    /// The person's answer to the confirmation [`Shell::end_session`] asked
    /// for: deletes the space, with Undo as for any session, or keeps it.
    pub fn delete_space(&mut self, delete: bool, cx: &mut Context<Self>) {
        if let Some(id) = self.sessions.deleting.take().filter(|_| delete) {
            let waking = self.sessions.waking.as_ref();
            if waking.is_some_and(|(session, ..)| *session == id)
                || self.watched().is_some_and(|(session, _)| session == id)
            {
                self.stop_watching(cx);
            }
            self.end_with(SessionCommand::DeleteSpace(id.clone()), &id, cx);
        }
        cx.notify();
    }

    /// The service still has the space: its row comes back.
    pub(super) fn delete_failed(&mut self, id: &str, error: &str, cx: &mut Context<Self>) {
        self.sessions.ended.undo(id, unix_ms());
        self.error = Some(format!("Could not delete the space: {error}"));
        cx.notify();
    }

    /// The session still ends: Undo is offered again for the time left.
    pub(super) fn undo_failed(&mut self, id: &str, error: &str, cx: &mut Context<Self>) {
        let undoing = self.sessions.undoing.take_if(|(undone, _)| undone == id);
        if let Some((id, until)) = undoing {
            self.sessions.ended.restore(id, until);
        }
        self.error = Some(format!("Could not undo: {error}"));
        cx.notify();
    }

    /// The space the section asks about deleting.
    pub fn deleting_space(&self) -> Option<&str> {
        self.sessions.deleting.as_deref()
    }

    fn end_with(&mut self, end: SessionCommand, id: &str, cx: &mut Context<Self>) {
        if !self.send(end, cx) {
            return;
        }
        self.sessions.ended.end(id, unix_ms());
        cx.spawn(async move |shell, cx| {
            cx.background_executor().timer(UNDO_FOR).await;
            let _ = shell.update(cx, |shell, cx| {
                shell.expire_ended();
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn expire_ended(&mut self) {
        let listed = self.sessions.list.as_deref().unwrap_or_default();
        self.sessions.ended.expire(unix_ms(), listed);
    }

    pub fn undo_end(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.sessions.ended.latest(unix_ms()).map(str::to_owned) else {
            return;
        };
        if let Some(until) = self.sessions.ended.undo(&id, unix_ms()) {
            self.sessions.undoing = Some((id.clone(), until));
            self.send(SessionCommand::CancelEnd(id), cx);
        }
        cx.notify();
    }

    pub fn revive_session(&mut self, id: String, cx: &mut Context<Self>) {
        self.revive(&id, cx);
    }

    /// Asks the service to revive `id`, unless it is at it; false when it
    /// cannot be asked.
    pub(super) fn revive(&mut self, id: &str, cx: &mut Context<Self>) -> bool {
        if self.sessions.reviving.iter().any(|reviving| reviving == id) {
            return true;
        }
        let sent = self.send(SessionCommand::Revive(id.to_owned()), cx);
        if sent {
            self.sessions.reviving.push(id.to_owned());
        }
        sent
    }

    pub(super) fn revived(&mut self, id: &str, error: Option<String>, cx: &mut Context<Self>) {
        self.sessions.reviving.retain(|reviving| reviving != id);
        if let Some(error) = error {
            let waking = &mut self.sessions.waking;
            waking.take_if(|(session, ..)| session == id);
            self.error = Some(format!("Could not revive the session: {error}"));
        }
        cx.notify();
    }

    /// How many sessions the section lists as Active and as Settled.
    pub fn session_counts(&self) -> (usize, usize) {
        let groups = self.session_groups();
        (groups.active.len(), groups.settled.len())
    }

    /// Whether the section is open.
    pub fn sessions_open(&self) -> bool {
        self.sessions.open
    }

    pub(super) fn session_groups(&self) -> sessions::Groups {
        let hidden = self.sessions.ended.hidden();
        let mut groups = sessions::groups(
            self.sessions.list.as_deref().unwrap_or_default(),
            unix_ms(),
            &hidden,
        );
        if let Some(stats) = self.fresh_stats() {
            sessions::add_stats(&mut groups, stats);
        }
        groups
    }

    /// [`Shell::session_groups`], with the tabs this app hosts out of
    /// sight offered to watch (#23).
    pub(super) fn offered_groups(&self, cx: &gpui::App) -> sessions::Groups {
        let mut groups = self.session_groups();
        sessions::add_backstage(
            &mut groups,
            self.sessions.list.as_deref().unwrap_or_default(),
            |id| engine_host::backstaged(cx, id).is_some(),
        );
        groups
    }

    /// The footer's line, once a stats read arrived.
    pub fn stats_totals(&self) -> Option<String> {
        self.fresh_stats().map(|s| sessions::totals(s).0)
    }

    pub(super) fn fresh_stats(&self) -> Option<&Stats> {
        self.sessions
            .stats
            .as_deref()
            .filter(|_| self.usage.stats_at.is_some_and(crate::usage::fresh))
    }

    /// The hover card of the session `id`, while the section lists it.
    pub fn session_card(&self, id: &str) -> Option<Vec<String>> {
        let groups = self.session_groups();
        let mut rows = groups.active.into_iter().chain(groups.settled);
        rows.find(|row| row.id == id).map(|row| row.card)
    }

    /// The browser's totals under the list, labelled as estimates.
    fn stats_footer(&self) -> Option<impl IntoElement + use<>> {
        let (line, note) = sessions::totals(self.fresh_stats()?);
        let place = Place::Sidebar(self.sidebar_width());
        Some(
            div()
                .id("sessions-stats")
                .flex_shrink_0()
                .px(theme::ui(10.))
                .py(theme::ui(4.))
                .border_t_1()
                .border_color(theme::LINE)
                .text_size(theme::ui(theme::TEXT_XS))
                .text_color(theme::FG_3)
                .truncate()
                .tooltip(move |window, cx| sidebar_hint::build(&note, None, place, window, cx))
                .child(line),
        )
    }

    /// The section above the sidebar's footer. The rail has no room for it.
    pub(super) fn sessions_section(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let groups = self.offered_groups(cx);
        let open = self.sessions.open;
        let summary: SharedString = match &self.sessions.list {
            Some(_) => sessions::summary(&groups).into(),
            None => "unavailable".into(),
        };
        let header = div()
            .id("sessions-header")
            .h(theme::ui(28.))
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap_1()
            .pl(theme::ui(10.))
            .pr(theme::ui(9.))
            .border_t_1()
            .border_color(theme::LINE)
            .text_size(theme::ui(theme::TEXT_XS))
            .text_color(theme::FG_3)
            .whitespace_nowrap()
            .overflow_hidden()
            .hover(|header| header.bg(theme::SURFACE))
            .on_click(cx.listener(|shell, _, _, cx| shell.toggle_sessions(cx)))
            .child(
                Icon::new(if open {
                    IconName::ChevronDown
                } else {
                    IconName::ChevronRight
                })
                .size(theme::ui(12.)),
            )
            .child(div().child("BROWSER SESSIONS"))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_right()
                    .child(summary),
            );
        let undo = self.sessions.ended.latest(unix_ms()).map(|id| {
            let ended = if self.is_space(id) {
                "Space deleted"
            } else {
                "Session ended"
            };
            div()
                .id("sessions-undo")
                .h(theme::ui(28.))
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_between()
                .px(theme::ui(10.))
                .text_size(theme::ui(theme::TEXT_XS))
                .text_color(theme::FG_2)
                .child(ended)
                .child(
                    Button::new("undo-end")
                        .ghost()
                        .xsmall()
                        .label("Undo")
                        .on_click(cx.listener(|shell, _, _, cx| shell.undo_end(cx))),
                )
        });
        let deleting = |rows: &[Row]| {
            let row = rows.iter().find(|r| self.deleting_space() == Some(&r.id));
            row.cloned()
        };
        let confirmation = deleting(&groups.active)
            .map(|row| (row, true))
            .or_else(|| deleting(&groups.settled).map(|row| (row, false)))
            .map(|(row, working)| self.delete_confirmation(&row, working, cx));
        div()
            .id("sessions")
            .flex_shrink_0()
            .flex()
            .flex_col()
            .child(header)
            .when(open, |section| {
                section
                    .when_some(undo, |section, undo| section.child(undo))
                    .children(confirmation)
                    .child(
                        div()
                            .id("sessions-list")
                            .max_h(self.sessions_list_height())
                            .flex()
                            .flex_col()
                            .gap(theme::ui(2.))
                            .px(theme::ui(6.))
                            .pb(theme::ui(4.))
                            .overflow_y_scroll()
                            .when(
                                groups.active.is_empty() && groups.settled.is_empty(),
                                |list| {
                                    list.child(
                                        div()
                                            .px(theme::ui(4.))
                                            .py(theme::ui(4.))
                                            .text_size(theme::ui(theme::TEXT_XS))
                                            .text_color(theme::FG_3)
                                            .child("No sessions"),
                                    )
                                },
                            )
                            .child(self.session_group("Active", &groups.active, false, cx))
                            .child(self.session_group("Settled", &groups.settled, true, cx)),
                    )
                    .children(self.stats_footer())
            })
    }

    fn session_group(
        &self,
        title: &'static str,
        rows: &[Row],
        settled: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        div()
            .flex()
            .flex_col()
            .gap(theme::ui(2.))
            .when(!rows.is_empty(), |group| {
                group.child(
                    div()
                        .px(theme::ui(4.))
                        .pt(theme::ui(4.))
                        .text_size(theme::ui(theme::TEXT_XS))
                        .text_color(theme::FG_3)
                        .child(format!("{title} · {}", rows.len())),
                )
            })
            .children(rows.iter().map(|row| {
                div()
                    .flex()
                    .flex_col()
                    .child(self.session_row(row, settled, cx))
                    .when(!row.watchable.is_empty(), |group| {
                        group.child(self.watch_buttons(row, cx))
                    })
            }))
    }

    /// What deleting the space of `row` loses, with Keep and Delete. Above
    /// the list, as Undo is: in it, a long list could scroll it out of sight.
    fn delete_confirmation(
        &self,
        row: &Row,
        working: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        div()
            .debug_selector(|| "delete-space".to_owned())
            .flex_shrink_0()
            .flex()
            .flex_col()
            .gap_1()
            .mx(theme::ui(10.))
            .my(theme::ui(2.))
            .p(theme::ui(8.))
            .rounded(theme::RADIUS_SM)
            .bg(theme::SURFACE_3)
            .text_size(theme::ui(theme::TEXT_XS))
            .text_color(theme::FG)
            .child(sessions::delete_warning(row, working))
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap_1()
                    .child(
                        Button::new("keep-space")
                            .ghost()
                            .xsmall()
                            .label("Keep")
                            .on_click(cx.listener(|shell, _, _, cx| shell.delete_space(false, cx))),
                    )
                    .child(
                        div()
                            .debug_selector(|| "confirm-delete-space".to_owned())
                            .child(
                                Button::new("confirm-delete-space")
                                    .danger()
                                    .xsmall()
                                    .label("Delete")
                                    .disabled(!self.can_act())
                                    .on_click(
                                        cx.listener(|shell, _, _, cx| shell.delete_space(true, cx)),
                                    ),
                            ),
                    ),
            )
    }

    /// One button per open tab of a headless session: it shows that tab
    /// live in the page area (#9).
    fn watch_buttons(&self, row: &Row, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let waking = self.sessions.waking.as_ref();
        let watched = self
            .watched()
            .or_else(|| waking.map(|(session, tab, _)| (session.as_str(), tab)));
        div()
            .flex()
            .flex_wrap()
            .gap_1()
            .pl(theme::ui(30.))
            .pb(theme::ui(2.))
            .children(row.watchable.iter().enumerate().map(|(i, tab)| {
                let (session, tab) = (row.id.clone(), Tab(tab.clone()));
                let banner = sessions::watch_banner(row);
                let selected = watched.is_some_and(|(s, t)| s == session && *t == tab);
                let id = format!("watch-{}-{}", row.id, tab.0);
                let hint = sessions::watch_tooltip(self.fresh_stats(), &row.id, &tab.0);
                let button = Button::new(SharedString::from(id.clone()))
                    .ghost()
                    .xsmall()
                    .label(format!("Tab {}", i + 1))
                    .selected(selected)
                    .accessibility_label(format!("Watch tab {} of {}", i + 1, row.label))
                    .disabled(!self.can_act())
                    .on_click(cx.listener(move |shell, _, _, cx| {
                        shell.watch_tab(session.clone(), tab.clone(), banner.clone(), cx);
                    }));
                let place = Place::Sidebar(self.sidebar_width());
                hinted(
                    SharedString::from(format!("{id}-hint")),
                    hint,
                    place,
                    button,
                )
            }))
    }

    fn session_row(
        &self,
        row: &Row,
        settled: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let card = row.card.clone();
        let place = Place::Sidebar(self.sidebar_width());
        let (avatar, color) = (row.avatar.clone(), row.color);
        let (end_id, revive_id) = (row.id.clone(), row.id.clone());
        let (end_tooltip, end_label) = if row.space {
            (
                "Delete space…",
                format!("Delete the space of {}", row.label),
            )
        } else {
            ("End session", format!("End {}", row.label))
        };
        div()
            .id(SharedString::from(format!("session-{}", row.id)))
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap_2()
            .px(theme::ui(4.))
            .py(theme::ui(3.))
            .rounded(theme::RADIUS_SM)
            .hover(|row| row.bg(theme::SURFACE))
            .when(settled, |row| row.opacity(0.7))
            .tooltip(move |window, cx| {
                sidebar_hint::build(
                    &card.join("\n"),
                    avatar.as_deref().map(|shapes| (shapes, color)),
                    place,
                    window,
                    cx,
                )
            })
            .child(match &row.avatar {
                Some(shapes) => avatar_view(shapes, ROW_AVATAR, row.color),
                None => glyph_chip(row.color, &row.glyph).size(theme::ui(18.)),
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            // Beside an avatar the glyph moves next to the
                            // label, where it stays legible.
                            .when(row.avatar.is_some(), |line| {
                                line.child(
                                    glyph_chip(row.color, &row.glyph)
                                        .h(theme::ui(14.))
                                        .px(theme::ui(3.)),
                                )
                            })
                            .child(
                                div()
                                    .truncate()
                                    .text_size(theme::ui(theme::TEXT_SM))
                                    .text_color(theme::FG)
                                    .child(row.label.clone()),
                            ),
                    )
                    .child(
                        div()
                            .truncate()
                            .text_size(theme::ui(theme::TEXT_XS))
                            .text_color(theme::FG_3)
                            .child(row.detail()),
                    ),
            )
            .when(row.needs_you, |line| {
                line.child(
                    div()
                        .flex_shrink_0()
                        .px(theme::ui(5.))
                        .rounded(theme::RADIUS_XS)
                        .bg(theme::SURFACE_3)
                        .text_size(theme::ui(theme::TEXT_XS))
                        .text_color(theme::INFO)
                        .child("needs you"),
                )
            })
            .when(settled, |line| {
                line.child(
                    Button::new(SharedString::from(format!("revive-{}", row.id)))
                        .ghost()
                        .xsmall()
                        .label("Revive")
                        .disabled(!self.can_act())
                        .on_click(cx.listener(move |shell, _, _, cx| {
                            shell.revive_session(revive_id.clone(), cx);
                        })),
                )
            })
            .child(hinted(
                SharedString::from(format!("end-{}-hint", row.id)),
                end_tooltip,
                place,
                Button::new(SharedString::from(format!("end-{}", row.id)))
                    .ghost()
                    .xsmall()
                    .icon(IconName::Close)
                    .accessibility_label(end_label)
                    .disabled(!self.can_act())
                    .on_click(cx.listener(move |shell, _, _, cx| {
                        shell.end_session(end_id.clone(), cx);
                    })),
            ))
    }
}

impl Shell {
    /// The list leaves room for tabs in a low window.
    fn sessions_list_height(&self) -> gpui::Pixels {
        let height = theme::ui(LIST_HEIGHT);
        self.viewport
            .map_or(height, |viewport| height.min(viewport.height * 0.35))
    }
}

/// The width of [`agent_chip`].
pub(super) const AGENT_CHIP: f32 = 20.;

/// A joined agent's color with its glyph, as tab rows and the list of
/// approved agents show it.
pub(super) fn agent_chip(mark: &AgentMark) -> gpui::Div {
    glyph_chip(sessions::chip_color(mark.color), &mark.glyph)
        .w(theme::ui(AGENT_CHIP))
        .h(theme::ui(14.))
}

/// The session's color with its glyph, sized by the caller.
fn glyph_chip(color: u32, glyph: &str) -> gpui::Div {
    div()
        .text_size(theme::ui(9.))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .rounded(theme::RADIUS_XS)
        .bg(gpui::rgb(color))
        .text_color(gpui::rgb(0x111111))
        .font_weight(gpui::FontWeight::BOLD)
        .child(glyph.to_owned())
}

/// Paints an avatar's shapes in a `size`-pixel square (#20); `color` is
/// the session's.
fn avatar_view(shapes: &[Shape], size: f32, color: u32) -> gpui::Div {
    let size = theme::ui(size);
    let unit = size / f32::from(GRID);
    let at = |v: u8| unit * f32::from(v);
    div()
        .relative()
        .flex_shrink_0()
        .size(size)
        .children(shapes.iter().map(|shape| {
            let fill: gpui::Fill = match shape.ink {
                Ink::Session => gpui::rgb(color).into(),
                Ink::Body => theme::BG.into(),
                Ink::Eye => theme::FG.into(),
            };
            div()
                .absolute()
                .left(at(shape.x))
                .top(at(shape.y))
                .w(at(shape.w))
                .h(at(shape.h))
                .rounded(at(shape.radius))
                .bg(fill)
        }))
}

impl From<SessionCommand> for Command {
    fn from(command: SessionCommand) -> Self {
        Self::Sessions(command)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use clast_browser_sdk::{Client, SessionState};
    use gpui::TestAppContext;

    use super::*;
    use crate::macos::start_test_service;

    #[gpui::test]
    fn the_sidebar_undoes_expires_and_revives_sessions_over_the_service(cx: &mut TestAppContext) {
        cx.update(gpui_component::init);
        let dir = tempfile::tempdir().unwrap();
        let (runtime, service, endpoint) = start_test_service(dir.path());
        service.set_end_grace(Duration::from_secs(2));
        let (first, second, settled, _first_agent, _second_agent) = runtime.block_on(async {
            let mut owner = endpoint.journal().await.unwrap();
            let first = owner.create_workspace().await.unwrap();
            let first_agent = Client::connect(&endpoint.socket, &first.token)
                .await
                .unwrap();
            let second = owner.create_workspace().await.unwrap();
            let second_agent = Client::connect(&endpoint.socket, &second.token)
                .await
                .unwrap();
            let settled = owner.create_workspace().await.unwrap();
            service
                .settle_once(Duration::ZERO, Duration::from_secs(60))
                .await;
            (
                first.workspace,
                second.workspace,
                settled.workspace,
                first_agent,
                second_agent,
            )
        });
        let (actions, mut commands) = mpsc::channel(8);
        let window = cx.add_window(|window, cx| {
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });
        window
            .update(cx, |shell, _, _| shell.connected = true)
            .unwrap();

        let (send, mut replies) = mpsc::channel(4);
        let mut dispatch = |cx: &mut TestAppContext, command: Command, expected| {
            let Command::Sessions(command) = command else {
                panic!("expected a session command");
            };
            let updates = runtime.block_on(async {
                assert!(command.run(&endpoint, &send).await);
                tokio::time::timeout(Duration::from_secs(5), async {
                    let mut updates = Vec::new();
                    for _ in 0..expected {
                        updates.push(replies.recv().await.unwrap());
                    }
                    updates
                })
                .await
                .expect("the session action returned its updates")
            });
            window
                .update(cx, |shell, window, cx| {
                    for update in updates {
                        shell.update(update, window, cx);
                    }
                    assert!(shell.error.is_none());
                })
                .unwrap();
        };
        let state = |id: &str| {
            runtime
                .block_on(endpoint.list_sessions())
                .unwrap()
                .into_iter()
                .find(|session| session.id == id)
                .map(|session| session.state)
        };
        let check_counts = |cx: &mut TestAppContext, expected| {
            window
                .update(cx, |shell, _, _| {
                    assert_eq!(shell.session_counts(), expected)
                })
                .unwrap();
        };

        dispatch(cx, SessionCommand::Refresh.into(), 1);
        check_counts(cx, (2, 1));
        window
            .update(cx, |shell, _, cx| shell.end_session(first.clone(), cx))
            .unwrap();
        check_counts(cx, (1, 1));
        dispatch(cx, commands.try_recv().unwrap(), 1);
        assert_eq!(state(&first), Some(SessionState::Ending));

        window
            .update(cx, |shell, _, cx| shell.undo_end(cx))
            .unwrap();
        check_counts(cx, (2, 1));
        dispatch(cx, commands.try_recv().unwrap(), 1);
        assert_eq!(state(&first), Some(SessionState::Active));

        window
            .update(cx, |shell, _, cx| shell.revive_session(settled.clone(), cx))
            .unwrap();
        check_counts(cx, (2, 1));
        dispatch(cx, commands.try_recv().unwrap(), 2);
        assert_eq!(state(&settled), Some(SessionState::Active));
        check_counts(cx, (3, 0));

        service.set_end_grace(Duration::from_millis(300));
        window
            .update(cx, |shell, _, cx| shell.end_session(second.clone(), cx))
            .unwrap();
        check_counts(cx, (2, 0));
        dispatch(cx, commands.try_recv().unwrap(), 1);
        runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(5), async {
                while endpoint
                    .list_sessions()
                    .await
                    .unwrap()
                    .iter()
                    .any(|session| session.id == second)
                {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("the ended session expired");
        });
        window
            .update(cx, |shell, _, _| shell.refresh_sessions())
            .unwrap();
        dispatch(cx, commands.try_recv().unwrap(), 1);
        window
            .update(cx, |shell, _, _| {
                let listed = shell.sessions.list.as_ref().unwrap();
                assert!(listed.iter().all(|session| session.id != second));
                assert!(shell.session_card(&second).is_none());
                assert!(shell.session_card(&first).is_some());
                assert!(shell.session_card(&settled).is_some());
            })
            .unwrap();
    }
}
