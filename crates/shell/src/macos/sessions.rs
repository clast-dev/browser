//! The Browser sessions section of the Mac window's sidebar: the shared view,
//! and what it needs from the connection to the service.

use clast_browser_sdk::{Endpoint, SessionInfo, Tab};
use gpui::{App, Context, Entity, SharedString, Subscription, Window, div, prelude::*};
use gpui_component::{ActiveTheme as _, Sizable as _, button::Button};
use tokio::sync::mpsc;

use super::menu_bar::Banners;
use super::{Action, Command, Shell, Update, engine_host};
use crate::TabCommand;
use crate::alerts::{self, Reveal, Target};
use crate::sessions::{self, Change, SessionKey};
use crate::ui::sessions::{Layout, SessionsEvent, SessionsView};

pub(super) enum SessionCommand {
    /// Read the list again.
    Refresh,
    /// Read what the browser and each session cost.
    Stats,
    /// And when the session was made that the person sees in the list.
    Change(Change, Option<u64>),
}

impl SessionCommand {
    /// Runs a session action and sends the new list; false means the UI closed.
    pub(super) async fn run(self, endpoint: &Endpoint, updates: &mpsc::Sender<Update>) -> bool {
        match self {
            Self::Refresh | Self::Stats => {}
            // A space's answer waits until this app hosts it.
            Self::Change(change @ Change::Revive(_), made) => {
                let (endpoint, updates) = (endpoint.clone(), updates.clone());
                tokio::spawn(async move {
                    let error = ask(&change, made, &endpoint).await.err();
                    let _ = updates.send(Update::SessionChange(change, error)).await;
                    let sessions = endpoint.list_sessions().await.ok();
                    let _ = updates.send(Update::Sessions(sessions)).await;
                });
                return true;
            }
            Self::Change(change, made) => {
                let error = ask(&change, made, endpoint).await.err();
                let _ = updates.send(Update::SessionChange(change, error)).await;
            }
        }
        let sessions = endpoint.list_sessions().await.ok();
        updates.send(Update::Sessions(sessions)).await.is_ok()
    }
}

/// Asks the service for `change` on a connection of its own. If the service
/// restarted since the click, another session can have the id: it is left
/// alone.
async fn ask(change: &Change, made: Option<u64>, endpoint: &Endpoint) -> Result<(), String> {
    let refused = |error| change.refused(&error);
    let mut client = endpoint.driver().await.map_err(refused)?;
    let listed = client.browser().list_sessions().await.map_err(refused)?;
    match listed.iter().find(|s| s.id == change.session()) {
        Some(session) if Some(session.created_ms) == made => change.run(&mut client).await,
        Some(_) => Err(change.could_not("it ended when the browser service restarted")),
        // It ended by itself since the list was read. Another can get the id
        // at any moment.
        None if matches!(change, Change::End(_)) => Ok(()),
        None => Err(change.could_not("the session is gone")),
    }
}

pub(super) struct SessionsUi {
    pub(super) open: bool,
    pub(super) view: Entity<SessionsView>,
    /// The space's tab to show, with its banner, once this app hosts it.
    pub(super) waking: Option<(SessionKey, Tab, String)>,
    _events: Subscription,
}

impl SessionsUi {
    pub(super) fn new(open: bool, window: &mut Window, cx: &mut Context<Shell>) -> Self {
        let view = cx.new(|_| {
            let mut view = SessionsView::new(Layout::Section);
            view.backstage = |cx, id| engine_host::backstaged(cx, id).is_some();
            view
        });
        let events = cx.subscribe_in(&view, window, |shell, _, event, window, cx| match event {
            SessionsEvent::Toggle => shell.toggle_sessions(cx),
            SessionsEvent::Watch {
                session,
                tab,
                banner,
            } => {
                // It would cover the page, or lie under an agent's view.
                shell.leave_history(window, cx);
                shell.watch_tab(session.id.clone(), tab.clone(), banner.clone(), cx);
            }
            SessionsEvent::Ask(change) => {
                shell.change_session(change.clone(), cx);
            }
            SessionsEvent::AddServer => shell.add_server(window, cx),
        });
        Self {
            open,
            view,
            waking: None,
            _events: events,
        }
    }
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
        if let (Some(own), None, Some(list)) = (&self.workspace, self.workspace_made, &list)
            && let Some(own) = list.iter().find(|session| session.id == *own)
        {
            // The service was too slow to say it when the window connected.
            self.workspace_made = Some(own.created_ms);
            self.tell_joins(cx);
        }
        if let Some(list) = &mut list {
            // The tab has its own row.
            list.retain(|s| !self.personal.workspaces.contains(&s.id));
        }
        // A shown backstage tab the session no longer has is closed.
        if let (Some(showing), Some(list)) = (&self.showing, &list)
            && !list
                .iter()
                .any(|s| s.id == showing.session && s.open_tabs.contains(&showing.tab.0))
        {
            self.stop_showing();
        }
        self.sessions
            .view
            .update(cx, |view, cx| view.set_list(list, cx));
        self.try_reveal(cx);
        cx.notify();
    }

    /// Shows what a request for the person is about (#11): its headless
    /// tab live, its tab in this window, or its session's row when the tab
    /// is gone. Waits for a session list read after the click: the last one
    /// can be up to [`sessions::POLL_EVERY`] old and miss a new tab. A
    /// window that is not connected yet reads one once it is.
    pub fn reveal_request(
        &mut self,
        (session, made): alerts::Named<'_>,
        target: Target,
        _cx: &mut Context<Self>,
    ) {
        if let Some(servers) = &mut self.servers {
            servers.reveal = None;
        }
        self.reveal = Some((session.to_owned(), made, target));
        self.refresh_sessions();
    }

    /// Shows what the alert with this [`alerts::Alert::id`] is about.
    pub(super) fn reveal_alert(&mut self, id: &str, cx: &mut Context<Self>) {
        if alerts::server_of(id).is_some() {
            self.reveal_server_request(id.to_owned(), cx);
        } else if let Some((session, target)) = alerts::notification_target(id) {
            self.reveal_request(session, target, cx);
        }
    }

    fn try_reveal(&mut self, cx: &mut Context<Self>) {
        let view = self.sessions.view.clone();
        let Some(listed) = view.read(cx).list().filter(|_| self.connected) else {
            return;
        };
        let Some((session, made, target)) = self.reveal.take() else {
            return;
        };
        // A restarted service can have given the id to another session.
        let is_it = match self.workspace.as_deref() == Some(&*session) {
            true => self.is_own_workspace((&session, made)),
            false => (listed.iter()).any(|s| s.id == session && Some(s.created_ms) == made),
        };
        // An ended request's tab is unknown: its session's row opens.
        let tab = alerts::tab_of(listed, &session, &target).unwrap_or_default();
        let own_tab = |tab: &str| self.frame.tabs().iter().any(|t| t.tab.0 == tab);
        let own = self
            .workspace
            .as_deref()
            .map(|id| (id, &own_tab as &dyn Fn(&str) -> bool));
        let target = match is_it {
            true => alerts::reveal(listed, &session, &tab, own),
            false => Reveal::Row,
        };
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
            .filter(|alert| {
                !alert.one_off() || self.is_own_workspace((&alert.session, alert.created_ms))
            })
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
                                    shell.reveal_alert(&id, cx);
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

    /// When the session `id` in the list was made. What the window does with it
    /// goes to that one alone: a restarted service gives the id to another.
    pub(super) fn session_made(&self, id: &str, cx: &App) -> Option<u64> {
        let key = self.sessions.view.read(cx).key(id)?;
        Some(key.created_ms)
    }

    /// Whether an alert is about this window's workspace, not about one that
    /// had its id before the service restarted. Without a time nobody knows.
    pub(super) fn is_own_workspace(&self, (id, made): alerts::Named<'_>) -> bool {
        self.workspace.as_deref() == Some(id) && made.is_some() && self.workspace_made == made
    }

    /// Whether session `id` is a project's own space (#21).
    pub(super) fn is_space(&self, id: &str, cx: &App) -> bool {
        self.sessions.view.read(cx).is_space(id)
    }

    /// Hides the row and offers Undo until the service's grace runs out. A
    /// project's own space asks first ([`Shell::delete_space`]).
    pub fn end_session(&mut self, id: String, cx: &mut Context<Self>) {
        let view = self.sessions.view.clone();
        if let Some(change) = view.update(cx, |view, cx| view.end(&id, cx)) {
            self.change_session(change, cx);
        }
    }

    /// The person's answer to the confirmation [`Shell::end_session`] asked
    /// for: deletes the space, with Undo as for any session, or keeps it.
    pub fn delete_space(&mut self, delete: bool, cx: &mut Context<Self>) {
        let view = self.sessions.view.clone();
        if let Some(change) = view.update(cx, |view, cx| view.delete_space(delete, cx)) {
            self.change_session(change, cx);
        }
    }

    /// The space the section asks about deleting.
    pub fn deleting_space<'a>(&self, cx: &'a App) -> Option<&'a str> {
        self.sessions.view.read(cx).deleting()
    }

    pub fn undo_end(&mut self, cx: &mut Context<Self>) {
        let view = self.sessions.view.clone();
        if let Some(change) = view.update(cx, |view, cx| view.undo(cx)) {
            self.change_session(change, cx);
        }
    }

    pub fn revive_session(&mut self, id: String, cx: &mut Context<Self>) {
        self.revive(&id, cx);
    }

    /// Asks the service to revive `id`, unless it is at it; false when it
    /// cannot be asked.
    pub(super) fn revive(&mut self, id: &str, cx: &mut Context<Self>) -> bool {
        let view = self.sessions.view.clone();
        match view.update(cx, |view, _| view.revive(id)) {
            Some(change) => self.change_session(change, cx),
            None => true,
        }
    }

    /// Asks the service for what the view shows as done; false when it cannot
    /// be asked.
    fn change_session(&mut self, change: Change, cx: &mut Context<Self>) -> bool {
        if let Change::DeleteSpace(id) = &change
            && (self.sessions.waking.as_ref()).is_some_and(|(session, ..)| session.id == *id)
                | self
                    .watched_here()
                    .is_some_and(|(session, _)| session == id)
        {
            self.stop_watching(cx);
        }
        let made = self.session_made(change.session(), cx);
        let sent = self.send(SessionCommand::Change(change.clone(), made), cx);
        if !sent {
            let view = self.sessions.view.clone();
            view.update(cx, |view, cx| view.failed(&change, cx));
        }
        sent
    }

    /// The service's answer to `change`: why it refused, if it did.
    pub(super) fn session_changed(
        &mut self,
        change: &Change,
        error: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let refused = error.is_some();
        self.sessions.view.update(cx, |view, cx| match refused {
            true => view.failed(change, cx),
            false => view.done(change),
        });
        if refused {
            if let Change::Revive(id) = change {
                let waking = &mut self.sessions.waking;
                waking.take_if(|(session, ..)| session.id == *id);
            }
            self.error = error;
        }
        cx.notify();
    }

    /// How many sessions the section lists as Active and as Settled.
    pub fn session_counts(&self, cx: &App) -> (usize, usize) {
        let groups = self.session_groups(cx);
        (groups.active.len(), groups.settled.len())
    }

    /// Whether the section is open.
    pub fn sessions_open(&self) -> bool {
        self.sessions.open
    }

    /// The section's rows, with the tabs this app hosts out of sight offered
    /// to watch (#23).
    pub(super) fn session_groups(&self, cx: &App) -> sessions::Groups {
        self.sessions.view.read(cx).groups(cx)
    }

    /// The footer's line, once a stats read arrived.
    pub fn stats_totals(&self, cx: &App) -> Option<String> {
        let stats = self.sessions.view.read(cx).fresh_stats()?;
        Some(sessions::totals(stats).0)
    }

    /// The hover card of the session `id`, while the section lists it.
    pub fn session_card(&self, id: &str, cx: &App) -> Option<Vec<String>> {
        let groups = self.session_groups(cx);
        let mut rows = groups.active.into_iter().chain(groups.settled);
        rows.find(|row| row.id == id).map(|row| row.card)
    }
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
    use crate::macos::{Restarted, start_test_service};

    #[test]
    fn a_change_to_a_session_that_is_gone_says_so_unless_it_was_to_end() {
        let restarted = Restarted::new();
        let gone = "w9".to_owned();
        let refused = |what| Err(format!("Could not {what}: the session is gone"));
        for (change, answer) in [
            (Change::End(gone.clone()), Ok(())),
            (Change::CancelEnd(gone.clone()), refused("undo")),
            (Change::Revive(gone), refused("revive the session")),
        ] {
            let asked = ask(&change, Some(1), &restarted.endpoint);
            assert_eq!(restarted.runtime.block_on(asked), answer, "{change:?}");
        }
    }

    /// Allow and Deny from a notification count for this workspace alone.
    #[gpui::test]
    fn an_alert_without_the_time_of_the_workspace_is_not_about_it(cx: &mut TestAppContext) {
        cx.update(gpui_component::init);
        let (actions, _commands) = mpsc::channel(8);
        let window = cx.add_window(|window, cx| {
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });
        window
            .update(cx, |shell, _, _| {
                shell.workspace = Some("w1".into());
                assert!(!shell.is_own_workspace(("w1", None)), "nobody knows");
                shell.workspace_made = Some(5);
                for (alert, own) in [
                    (("w1", Some(5)), true),
                    (("w1", Some(4)), false),
                    (("w1", None), false),
                    (("w2", Some(5)), false),
                ] {
                    assert_eq!(shell.is_own_workspace(alert), own, "{alert:?}");
                }
            })
            .unwrap();
        // The service was slow when the window connected: the list says it.
        let mut listed = Restarted::new().before;
        listed.id = "w1".into();
        let made = listed.created_ms;
        window
            .update(cx, |shell, window, cx| {
                shell.connected = true;
                shell.workspace_made = None;
                shell.update(Update::Sessions(Some(vec![listed])), window, cx);
                assert!(shell.is_own_workspace(("w1", Some(made))));
                // A list from before the restart still has the old one.
                shell.workspace_made = Some(made + 1);
                shell.frame.opened(Tab("t1".into()));
                shell.reveal = Some(("w1".into(), Some(made), Target::Tab("t1".into())));
                shell.try_reveal(cx);
                assert!(shell.sessions.open, "the list, not the tab of that name");
            })
            .unwrap();
    }

    /// The service restarts between the click and the change.
    #[gpui::test]
    fn a_change_never_reaches_a_session_that_got_the_id_since(cx: &mut TestAppContext) {
        cx.update(gpui_component::init);
        let mut restarted = Restarted::new();
        let (actions, mut commands) = mpsc::channel(8);
        let window = cx.add_window(|window, cx| {
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });
        let id = restarted.before.id.clone();
        type Click = fn(&mut Shell, String, &mut Context<Shell>);
        let clicks: [(Click, &str); 4] = [
            (|shell, id, cx| shell.end_session(id, cx), "end the session"),
            (
                |shell, id, cx| {
                    shell.end_session(id, cx);
                    shell.undo_end(cx);
                },
                "undo",
            ),
            (
                |shell, id, cx| shell.revive_session(id, cx),
                "revive the session",
            ),
            (
                |shell, id, cx| {
                    shell.change_session(Change::DeleteSpace(id), cx);
                },
                "delete the space",
            ),
        ];
        for (click, what) in clicks {
            let listed = vec![restarted.before.clone()];
            window
                .update(cx, |shell, window, cx| {
                    shell.connected = true;
                    shell.update(Update::Sessions(Some(listed)), window, cx);
                    click(shell, id.clone(), cx);
                })
                .unwrap();
            let sent = std::iter::from_fn(|| commands.try_recv().ok()).last();
            let Some(Command::Sessions(command)) = sent else {
                panic!("{what}: no session command");
            };
            let (send, mut replies) = mpsc::channel(4);
            let answer = restarted.runtime.block_on(async {
                command.run(&restarted.endpoint, &send).await;
                let answer = tokio::time::timeout(Duration::from_secs(5), replies.recv());
                answer.await.expect("the change has an answer").unwrap()
            });
            window
                .update(cx, |shell, window, cx| {
                    shell.update(answer, window, cx);
                    let why = "it ended when the browser service restarted";
                    assert_eq!(shell.error.take(), Some(format!("Could not {what}: {why}")));
                })
                .unwrap();
            restarted.is_untouched();
        }
    }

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
                .update(cx, |shell, _, cx| {
                    assert_eq!(shell.session_counts(cx), expected)
                })
                .unwrap();
        };

        dispatch(cx, SessionCommand::Refresh.into(), 1);
        check_counts(cx, (2, 1));
        window
            .update(cx, |shell, _, cx| shell.end_session(first.clone(), cx))
            .unwrap();
        check_counts(cx, (1, 1));
        // The answer, then the list.
        dispatch(cx, commands.try_recv().unwrap(), 2);
        assert_eq!(state(&first), Some(SessionState::Ending));

        window
            .update(cx, |shell, _, cx| shell.undo_end(cx))
            .unwrap();
        check_counts(cx, (2, 1));
        dispatch(cx, commands.try_recv().unwrap(), 2);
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
        dispatch(cx, commands.try_recv().unwrap(), 2);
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
            .update(cx, |shell, _, cx| {
                let listed = shell.sessions.view.read(cx).list().unwrap();
                assert!(listed.iter().all(|session| session.id != second));
                assert!(shell.session_card(&second, cx).is_none());
                assert!(shell.session_card(&first, cx).is_some());
                assert!(shell.session_card(&settled, cx).is_some());
            })
            .unwrap();
    }
}
