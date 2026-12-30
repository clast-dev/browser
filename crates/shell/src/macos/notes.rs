use gpui::{
    App, AppContext as _, Context, Div, Entity, FocusHandle, Stateful, Styled as _, Subscription,
    Window,
};
use gpui_component::{
    Disableable as _, Selectable as _,
    button::{Button, ButtonVariants as _},
};
use gpui_kit_assets::IconName;

use super::popup::{Corner, MENU_INSET};
use super::share::ShareCommand;
use super::sidebar_hint::{self, Place, hinted};
use super::{Shell, focus_chrome, theme, toolbar};
use crate::ui::notes::{HandoverTarget, HandoverWay, NotesEvent, NotesFacts, NotesView, Unsent};
use crate::ui::viewer::Captures;
use crate::{Action, Frame, NotesAction, PickerState, TabCommand};

pub(super) struct NotesPanel {
    pub(super) view: Entity<NotesView>,
    events: Option<Subscription>,
}

impl NotesPanel {
    pub(super) fn new(cx: &mut Context<Shell>) -> Self {
        let view = cx.new(|_| {
            NotesView::new(
                Some(|text, window, cx| {
                    sidebar_hint::build(text, None, Place::Pointer, window, cx)
                }),
                Some("⌥⌘P"),
            )
        });
        Self { view, events: None }
    }

    fn listen(&mut self, window: &Window, cx: &mut Context<Shell>) {
        self.events
            .get_or_insert_with(|| cx.subscribe_in(&self.view, window, Shell::notes_event));
    }

    /// Whether the tab on show has a new draft, and the unsaved words whose
    /// note is gone.
    pub(super) fn sync(
        &self,
        before: &Frame,
        frame: &Frame,
        cx: &mut Context<Shell>,
    ) -> (bool, Option<Unsent>) {
        let unsent = self.view.read(cx).unsent_edit(cx);
        self.view.update(cx, |view, cx| view.set_frame(frame, cx));
        let kept = self.view.read(cx).edit_focus(cx).is_some();
        let drafted = frame.active().is_some_and(|active| {
            frame.notes().drafts_on(&active.tab) > before.notes().drafts_on(&active.tab)
        });
        (drafted, unsent.filter(|_| !kept))
    }
}

impl Shell {
    pub(super) fn prepare_notes_panel(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<NotesView>> {
        // The list used to be a single element in the window. Keep its scroll
        // position across a view swap, until the panel is hidden.
        let scroll = if self.notes_visible {
            Some(
                self.notes_scroll
                    .get_or_insert_with(gpui::ScrollHandle::new)
                    .clone(),
            )
        } else {
            self.notes_scroll = None;
            None
        };
        let shown = self.notes_tab();
        let active = self
            .notes_frame()
            .active()
            .filter(|row| shown.as_ref() == Some(&row.tab));
        let own = self.watched_notes().is_none();
        let personal = self.personal_tab().filter(|_| !own);
        let facts = NotesFacts {
            shown,
            can_act: self.can_act(),
            repick_blocked: self.annotate_blocked().or_else(|| {
                self.recording
                    .recording_local(cx)
                    .then_some("Finish what you are doing on the page first")
            }),
            agent: match personal {
                Some(tab) => self.personal.access(tab).is_some(),
                None => !own || active.is_none_or(|row| self.has_note_agent(&row.tab)),
            },
            // A watched tab is its agent's own, and nobody joins the person's.
            joined: personal.is_none() && (!own || self.has_joined_agent()),
            shareable: own || personal.is_some(),
            conn: self.share_conn(),
            stays_on_tab: !own,
            scroll,
            send_menu: true,
            fills: false,
        };
        let panel = match &mut self.watching {
            Some(watch) if watch.notes.tab.is_some() => {
                watch.notes.ui.get_or_insert_with(|| NotesPanel::new(cx))
            }
            _ => &mut self.notes,
        };
        panel.listen(window, cx);
        panel.view.update(cx, |view, _| view.set_facts(facts));
        let view = panel.view.clone();
        // A draft of the window's own tab can come in late and open the panel.
        (self.notes_visible && self.takes_notes()).then_some(view)
    }

    fn notes_event(
        &mut self,
        view: &Entity<NotesView>,
        event: &NotesEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.notes_view() != Some(view) {
            return;
        }
        match event {
            NotesEvent::Act(action) if action.picks() => {
                self.start_pick(action.clone(), window, cx)
            }
            NotesEvent::Act(action) => {
                let sent = self.act_on_notes(action.clone(), cx);
                if action.submits_edit() {
                    view.update(cx, |view, cx| view.edit_dispatched(sent, cx));
                } else if action.changes_group() {
                    view.update(cx, |view, cx| view.group_dispatched(sent, cx));
                }
                if matches!(action, NotesAction::DropPick) {
                    // The reply shortcut also goes away when Cancel drops a reply.
                    cx.notify();
                }
            }
            NotesEvent::SelectTab(tab) => {
                self.send(Action::Tab(TabCommand::Select(tab.clone())), cx);
            }
            NotesEvent::Handover(target, way) => self.hand_over_notes(target, *way, cx),
            NotesEvent::SendMenu { target, at, items } => {
                let target = target.clone();
                self.show_menu(
                    items.to_vec(),
                    // Below the button, not over it.
                    *at + gpui::point(gpui::px(0.), gpui::px(MENU_INSET)),
                    Corner::TopRight,
                    window,
                    cx,
                    move |shell, index, cx| {
                        shell.hand_over_notes(&target, HandoverWay::ALL[index], cx);
                    },
                );
            }
            NotesEvent::OpenCapture(capture) => self.open_viewer(
                capture.text.clone(),
                Captures::new(capture.images.clone(), capture.comparison),
                capture.after,
                capture.focus.clone(),
                window,
                cx,
            ),
            NotesEvent::FocusField(field) => {
                self.focus_note_field(field, window, cx);
                cx.notify();
            }
        }
    }

    pub(super) fn is_replying(&self, cx: &App) -> bool {
        self.notes_view()
            .is_some_and(|view| view.read(cx).replying_to().is_some())
    }

    pub(super) fn pick_again(&mut self, cx: &mut Context<Self>) {
        if let Some(view) = self.notes_view() {
            view.update(cx, |view, cx| view.pick_again(cx));
        }
    }

    pub(super) fn refocus_reply(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let focus = self
            .notes_view()
            .and_then(|view| view.update(cx, |view, cx| view.take_reply_focus(cx)));
        if let Some(focus) = focus {
            self.focus_note_field(&focus, window, cx);
        }
    }

    pub(super) fn picker_button(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        // A pick waiting in the window's own tab is not one of the agent's tab
        // over it.
        let active = self.notes_tab().filter(|_| self.showing.is_none());
        let picker = active
            .as_ref()
            .and_then(|tab| self.notes_frame().notes().picker(tab));
        let picking = picker.is_some();
        // A pick under way can always be cancelled.
        let blocked = self.annotate_blocked().filter(|_| !picking);
        let (picker_label, tooltip) = if picking {
            ("Cancel pick", "Cancel pick (Escape)")
        } else if let Some(why) = blocked {
            ("Annotate", why)
        } else {
            ("Annotate", "Annotate")
        };
        let button = Button::new("pick-element")
            .ghost()
            .size(theme::ui(toolbar::BUTTON))
            .icon(IconName::SquareMousePointer)
            .selected(picking)
            .accessibility_label(picker_label)
            .disabled(
                !self.can_act()
                    || self.recording.recording_local(cx)
                    || active.is_none()
                    || blocked.is_some()
                    || self.watching.as_ref().is_some_and(|watch| {
                        self.recording.is_open(cx) || (watch.notes.arming() && !picking)
                    })
                    || matches!(picker, Some(PickerState::Cancelling)),
            )
            .on_click(cx.listener(|shell, _, window, cx| {
                let Some(tab) = shell.notes_tab() else {
                    return;
                };
                match shell.notes_frame().notes().picker(&tab) {
                    None => {
                        shell.start_pick(NotesAction::Annotate(tab), window, cx);
                    }
                    Some(PickerState::Picked { .. }) => {
                        shell.act_on_notes(NotesAction::Discard(tab), cx);
                    }
                    Some(PickerState::Picking) => {
                        shell.act_on_notes(NotesAction::CancelPick(tab), cx);
                    }
                    _ => {}
                }
            }));
        hinted("pick-element-hint", tooltip, Place::Toolbar, button)
    }

    fn start_pick(&mut self, action: NotesAction, window: &mut Window, cx: &mut Context<Self>) {
        // The button or the panel may be a draw behind what shows now.
        if let Some(why) = self.annotate_blocked() {
            self.error = Some(why.into());
            cx.notify();
            return;
        }
        if !self.act_on_notes(action, cx) {
            return;
        }
        if self.watched_notes().is_some() {
            // The window keeps the keys: Escape ends the pick.
            self.watch_view.blur();
            focus_chrome(window);
            self.focus.focus(window, cx);
        } else {
            self.focus_page(window, cx);
        }
    }

    fn focus_note_field(
        &mut self,
        field: &FocusHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.page_should_have_focus = false;
        self.focus_page_on_mount = false;
        focus_chrome(window);
        field.focus(window, cx);
    }

    pub(super) fn notes_button(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let label = if self.notes_visible {
            "Hide notes"
        } else {
            "Show notes"
        };
        let button = Button::new("toggle-notes")
            .ghost()
            .size(theme::ui(toolbar::BUTTON))
            .icon(IconName::StickyNote)
            .selected(self.notes_visible)
            .accessibility_label(label)
            .on_click(cx.listener(|shell, _, _, cx| {
                shell.notes_visible = !shell.notes_visible;
                if shell.notes_visible {
                    shell.start_watched_notes(cx);
                }
                shell.watch_note_agents();
                cx.notify();
            }));
        hinted("toggle-notes-hint", label, Place::Toolbar, button)
    }

    fn hand_over_notes(
        &mut self,
        handover: &HandoverTarget,
        way: HandoverWay,
        cx: &mut Context<Self>,
    ) {
        // The tab may have closed, or the window reconnected to a workspace
        // that reuses its id, while the menu was open.
        let Some(tab) = handover.tab.clone().filter(|tab| {
            self.share_conn() == handover.conn
                && self.notes_frame().tabs().iter().any(|row| row.tab == *tab)
        }) else {
            return;
        };
        match way {
            HandoverWay::Send => drop(self.act_on_notes(NotesAction::Send(tab), cx)),
            HandoverWay::Copy => match self.personal_tab().cloned() {
                Some(tab) => self.copy_personal(tab, true, cx),
                None => self.send_share(ShareCommand::Copy { tab, notes: true }, cx),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::super::{Command, Shell, Update, start_test_service};
    use crate::ui::tabs::tab_tooltip;
    use crate::{Action, Frame, NotesAction, NotesFrame};
    use clast_browser_sdk::{Client, Event, Tab};
    use gpui::{TestAppContext, VisualTestContext, Window};
    use tokio::sync::mpsc;

    #[gpui::test]
    fn the_panel_lists_the_last_notes_after_a_lost_connection(cx: &mut TestAppContext) {
        cx.update(crate::ui::init);
        let window = cx.add_window(|window, cx| {
            let (actions, _) = mpsc::channel(1);
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });
        let note = serde_json::json!({
            "note": "n1", "tab": "t1", "url": "about:blank", "revision": 1, "ref": "e1",
            "element": {"origin": "about:blank", "nonce": "fixture", "text": "button"},
            "text": "Original text", "request_revision": 1, "round": 1,
            "status": "draft", "screenshot": true,
        });
        let mut png = Vec::new();
        png::Encoder::new(&mut png, 1, 1)
            .write_header()
            .unwrap()
            .write_image_data(&[128])
            .unwrap();
        let mut frame = Frame::default();
        frame.opened(Tab("t1".into()));
        frame.notes = NotesFrame::for_panel_test(
            vec![serde_json::from_value(note).unwrap()],
            Some(("n1".into(), png)),
        );
        window
            .update(cx, |shell, window, cx| {
                shell.update(Update::Changed(frame), window, cx);
                shell.disconnect(None, window, cx);
                shell.notes_visible = true;
                cx.notify();
            })
            .unwrap();
        let mut window = VisualTestContext::from_window(window.into(), cx);
        window.run_until_parked();
        assert!(window.debug_bounds("note-edit-n1").is_some());
        assert!(
            window.debug_bounds("note-before-n1").is_some(),
            "its capture"
        );
    }

    /// #996: the window's own tab can be selected and out of sight.
    #[gpui::test]
    fn a_pick_starts_only_in_a_tab_on_screen(cx: &mut TestAppContext) {
        cx.update(gpui_component::init);
        let (actions, mut commands) = mpsc::channel(8);
        let window = cx.add_window(|window, cx| {
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });
        let own = Tab("t1".into());
        window
            .update(cx, |shell, window, cx| {
                shell.connected = true;
                shell.frame.opened(own.clone());
                shell.frame.tabs.tabs_mut()[0].url = "https://example.com/".into();
                let mut picks = |shell: &mut Shell, window: &mut Window, cx: &mut _| {
                    while commands.try_recv().is_ok() {}
                    shell.start_pick(NotesAction::Annotate(own.clone()), window, cx);
                    matches!(
                        commands.try_recv(),
                        Ok(Command::Browser(Action::Notes(NotesAction::Annotate(tab)))) if tab == own
                    )
                };
                shell.show_home(window, cx);
                assert!(!picks(shell, window, cx), "behind the start page");
                assert_eq!(shell.error.as_deref(), shell.annotate_blocked());
                shell.leave_home(window, cx);

                shell.toggle_history(window, cx);
                assert!(!picks(shell, window, cx), "behind History");
                shell.toggle_history(window, cx);

                assert!(picks(shell, window, cx), "on screen");

                shell.frame.tabs.tabs_mut()[0].url = "about:blank".into();
                assert!(!picks(shell, window, cx), "behind the new-tab page");
            })
            .unwrap();
    }

    #[gpui::test]
    fn a_claim_updates_only_its_tabs_holder_in_the_sidebar(cx: &mut TestAppContext) {
        cx.update(gpui_component::init);
        let dir = tempfile::tempdir().unwrap();
        let (runtime, _, endpoint) = start_test_service(dir.path());
        let (mut frame, mut events, mut claims, first, second) = runtime.block_on(async {
            let grant = endpoint
                .journal()
                .await
                .unwrap()
                .create_workspace()
                .await
                .unwrap();
            let mut agent = Client::connect(&endpoint.socket, &grant.token)
                .await
                .unwrap();
            let first = agent.open_tab(None).await.unwrap();
            let second = agent.open_tab(None).await.unwrap();
            let person = Client::connect(&endpoint.socket, &grant.host_token)
                .await
                .unwrap();
            let events = person.subscribe().await.unwrap();
            let mut frame = Frame::default();
            frame.tabs.replace(agent.list_tabs().await.unwrap());
            let claims = clast_browser_sdk::NoteClaims::open(agent, "Example agent")
                .await
                .unwrap();
            (frame, events, claims, first, second)
        });
        let window = cx.add_window(|window, cx| {
            let (actions, _) = mpsc::channel(1);
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });
        for (holder, tooltip) in [
            (Some("Example agent"), "Page (notes go to Example agent)"),
            (None, "Page"),
        ] {
            let event = runtime.block_on(async {
                if holder.is_some() {
                    claims.claim(&first).await.unwrap();
                } else {
                    claims.release(&first).await.unwrap();
                }
                tokio::time::timeout(Duration::from_secs(5), async {
                    loop {
                        let event = events.next().await.unwrap().unwrap();
                        if let Event::NotesClaimed { tab, holder: heard } = &event {
                            assert_eq!(*tab, first.0);
                            assert_eq!(heard.as_deref(), holder);
                            break event;
                        }
                    }
                })
                .await
                .expect("the shell heard the claim update")
            });
            frame.apply(&event);
            window
                .update(cx, |shell, window, cx| {
                    shell.update(Update::Changed(frame.clone()), window, cx);
                    let tabs = shell.frame().tabs();
                    let claimed = tabs.iter().find(|row| row.tab == first).unwrap();
                    let notes = shell.frame().notes();
                    assert_eq!(notes.holder(&first), holder);
                    assert_eq!(
                        tab_tooltip(claimed, notes.holder(&first), &"Page".into(), false),
                        tooltip
                    );
                    assert!(tabs.iter().any(|row| row.tab == second));
                    assert!(notes.holder(&second).is_none());
                })
                .unwrap();
        }
    }
}
