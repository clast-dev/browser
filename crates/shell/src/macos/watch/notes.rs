//! The notes of a watched agent tab or a personal Chromium tab in the window
//! (#352): what the panel and the editor show, and the worker that serves
//! them, started by the first Annotate or once the Notes panel shows. The
//! panel alone does not make a personal tab known to the service.

use std::collections::HashMap;

use gpui::{Entity, div, prelude::*};
use gpui_component::{
    ActiveTheme as _, Sizable as _,
    button::{Button, ButtonVariants as _},
};

use super::*;
use crate::macos::{annotation::Composer, notes::NotesPanel};
use crate::sessions::SessionKey;
use crate::ui::notes::{NotesView, Unsent};
use crate::watched_notes::{self, Command as NotesCommand, Done};
use crate::{Action, Frame as Notes, NotesAction};

#[derive(Default)]
pub(in crate::macos) struct WatchedNotes {
    /// What the service calls the tab. `None` for one that takes no notes.
    pub(in crate::macos) tab: Option<Tab>,
    pub(in crate::macos) frame: Notes,
    pub(in crate::macos) ui: Option<NotesPanel>,
    pub(in crate::macos) editors: HashMap<String, Composer>,
    commands: Option<mpsc::UnboundedSender<NotesCommand>>,
    /// An Annotate the worker has not answered yet.
    arming: bool,
    gestures: Rc<Gestures>,
    /// The note an Add is under way for.
    adding: Option<Words>,
}

/// What the person's pointer did in the frame while they annotate.
#[derive(Default)]
struct Gestures {
    /// The button went down in the frame: the rest of the press is no
    /// drag of the window's, such as a sidebar's edge.
    pressed: Cell<bool>,
}

/// The workspace the tab is in.
enum Session {
    /// And when it was made ([`Shell::session_made`]).
    Known(String, Option<u64>),
    /// Of a personal tab, once the service knows it.
    Asked(oneshot::Receiver<SessionKey>),
}

/// Starts the notes of a watched tab.
pub(in crate::macos) struct NotesStart {
    session: Session,
    tab: Tab,
    slot: Arc<FrameSlot>,
    commands: mpsc::UnboundedReceiver<NotesCommand>,
}

/// Words that no note has, by the window's own count.
#[derive(Default)]
pub(in crate::macos) struct Unfinished {
    /// Being added or saved while their watch ended: its worker still answers.
    adding: Vec<(Arc<FrameSlot>, Words)>,
    /// Shown until the person dismisses them.
    lost: Vec<(u64, Words)>,
    next: u64,
}

struct Words {
    of: Writing,
    /// The address of the page they were written on.
    page: String,
    text: String,
    /// They were sent off, and nobody said what became of them.
    unanswered: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum Writing {
    Note,
    Edit,
    Reply,
}

impl Words {
    fn notice(&self) -> String {
        let Self { page, text, .. } = self;
        let (what, done) = match self.of {
            Writing::Note => ("note on", "added"),
            Writing::Edit => ("edit of a note on", "saved"),
            Writing::Reply => ("reply to a note on", "sent"),
        };
        let was = match self.unanswered {
            true => "may not have been",
            false => "was not",
        };
        format!("Your {what} {page} {was} {done}: {text}")
    }
}

impl From<Unsent> for Words {
    fn from(unsent: Unsent) -> Self {
        Self {
            of: match unsent.reply {
                true => Writing::Reply,
                false => Writing::Edit,
            },
            page: unsent.page,
            text: unsent.text.into(),
            unanswered: unsent.pending,
        }
    }
}

impl Unfinished {
    fn lose(&mut self, words: Words) {
        self.next += 1;
        self.lost.push((self.next, words));
    }

    pub(in crate::macos) fn lose_edit(&mut self, unsent: Option<Unsent>) {
        if let Some(unsent) = unsent {
            self.lose(unsent.into());
        }
    }

    /// The worker of a watch that ended took the words `done` is about, or
    /// did not.
    fn answered(&mut self, slot: &Arc<FrameSlot>, done: Done, taken: bool) {
        let ours = |(from, words): &mut (Arc<FrameSlot>, Words)| {
            let about = match done {
                Done::Add => words.of == Writing::Note,
                Done::Edit => words.of != Writing::Note,
                Done::Ended => true,
                _ => false,
            };
            about && Arc::ptr_eq(from, slot)
        };
        let words: Vec<_> = self.adding.extract_if(.., ours).collect();
        if !taken {
            for (_, words) in words {
                let unanswered = done == Done::Ended;
                self.lose(Words {
                    unanswered,
                    ..words
                });
            }
        }
    }
}

impl WatchedNotes {
    pub(super) fn on(tab: Tab) -> Self {
        Self {
            tab: Some(tab),
            ..Self::default()
        }
    }

    pub(in crate::macos) fn arming(&self) -> bool {
        self.arming
    }
}

impl From<NotesStart> for Command {
    fn from(start: NotesStart) -> Self {
        Self::WatchNotes(start)
    }
}

impl NotesStart {
    /// Runs until the window drops the watch, whichever connection of the
    /// window started it, so that it can end its grant.
    pub(in crate::macos) fn run(self, endpoint: &Endpoint, updates: mpsc::Sender<Update>) {
        let slot = self.slot;
        let wrap = move |update| Update::WatchNotes(slot.clone(), update);
        let endpoint = LocalEndpoint::from(endpoint);
        let (session, tab, commands) = (self.session, self.tab, self.commands);
        tokio::spawn(async move {
            let (session, made) = match session {
                Session::Known(session, made) => (session, made),
                Session::Asked(answer) => match answer.await {
                    Ok(session) => (session.id, Some(session.created_ms)),
                    // The relay said why.
                    Err(_) => {
                        let ended = watched_notes::Update {
                            frame: Notes::default(),
                            error: None,
                            done: Done::Ended,
                        };
                        let _ = updates.send(wrap(ended)).await;
                        return;
                    }
                },
            };
            let endpoint = endpoint.for_session(&session, made);
            watched_notes::run(endpoint, session, tab, commands, updates, wrap).await;
        });
    }
}

/// The person's pointer in the frame while they annotate: it goes to the
/// picker, along with navigation keys when the page has focus.
pub(in crate::macos) struct Pointer {
    commands: mpsc::UnboundedSender<NotesCommand>,
    gestures: Rc<Gestures>,
    tab: Tab,
    /// No field of the window has the keys, so Escape is the pick's.
    escape: bool,
}

impl Pointer {
    /// Sends what `event` is; true when the window must not see it.
    pub(super) fn handle(&self, target: &Target, event: &NSEvent) -> bool {
        let kind = event.r#type();
        if kind == NSEventType::KeyDown {
            // The note's own editor has the keys once a target is picked.
            const ESCAPE: u16 = 53;
            let writing = target
                .view
                .window()
                .and_then(|window| window.firstResponder())
                .is_some_and(|responder| responder.downcast::<NSTextView>().is_ok());
            if writing || !self.escape {
                return false;
            }
            if event.keyCode() == ESCAPE {
                let discard = NotesAction::Discard(self.tab.clone());
                return self.commands.send(NotesCommand::Act(discard)).is_ok();
            }
            let flags = event.modifierFlags();
            if flags.intersects(
                NSEventModifierFlags::Command
                    | NSEventModifierFlags::Option
                    | NSEventModifierFlags::Control,
            ) {
                return false;
            }
            if event.isARepeat() && matches!(event.keyCode(), 36 | 76) {
                return true;
            }
            let text = event
                .characters()
                .map(|s| s.to_string())
                .unwrap_or_default();
            let key = ViewEvent::Key {
                code: event.keyCode(),
                text: &text,
                held: Modifiers {
                    shift: flags.contains(NSEventModifierFlags::Shift),
                    ..Modifiers::default()
                },
                composing: false,
            };
            let mut focus = ViewFocus::new(true);
            focus.keys = true;
            if let Some(ViewInput::Drive(input)) = focus.input(key)
                && matches!(&input, DriveInput::Key { key } if watched_notes::pick_key(key))
            {
                return self.commands.send(NotesCommand::Input(input)).is_ok();
            }
            return false;
        }
        match kind {
            NSEventType::LeftMouseDragged => return self.gestures.pressed.get(),
            NSEventType::LeftMouseUp => return self.gestures.pressed.take(),
            _ => {}
        }
        if !target.under(event) {
            return false;
        }
        let Some([x, y]) = target.page_point(event) else {
            return false;
        };
        let input = match kind {
            NSEventType::MouseMoved => DriveInput::Move {
                x,
                y,
                pressed: false,
            },
            NSEventType::LeftMouseDown => {
                self.gestures.pressed.set(true);
                if event.clickCount() > 1 {
                    return true;
                }
                DriveInput::Click {
                    x,
                    y,
                    count: 1,
                    extend: event.modifierFlags().contains(NSEventModifierFlags::Shift),
                }
            }
            NSEventType::ScrollWheel => {
                let scroll = ViewEvent::Scroll {
                    at: Some([x, y]),
                    delta: [event.scrollingDeltaX(), event.scrollingDeltaY()],
                    precise: event.hasPreciseScrollingDeltas(),
                };
                let Some(ViewInput::Drive(wheel)) = ViewFocus::new(true).input(scroll) else {
                    return true;
                };
                wheel
            }
            _ => return false,
        };
        let sent = self.commands.send(NotesCommand::Input(input)).is_ok();
        // A hover is the window's too: its own cursor and hover follow it.
        sent && kind != NSEventType::MouseMoved
    }
}

impl Shell {
    /// The notes of the watched agent tab or the personal tab, which the
    /// window shows in place of those of its own page.
    pub(in crate::macos) fn watched_notes(&self) -> Option<&WatchedNotes> {
        let notes = self.watching.as_ref().map(|watch| &watch.notes);
        notes.filter(|notes| notes.tab.is_some())
    }

    /// The tabs and notes the Notes panel shows: those of the workspace the
    /// watched or personal tab is in, else the window's own.
    pub fn notes_frame(&self) -> &Notes {
        self.watched_notes()
            .map_or(&self.frame, |notes| &notes.frame)
    }

    pub(in crate::macos) fn notes_view(&self) -> Option<&Entity<NotesView>> {
        match self.watched_notes() {
            Some(notes) => notes.ui.as_ref().map(|panel| &panel.view),
            None => Some(&self.notes.view),
        }
    }

    pub(in crate::macos) fn note_editors(&self) -> &HashMap<String, Composer> {
        self.watched_notes()
            .map_or(&self.note_editors, |notes| &notes.editors)
    }

    pub(in crate::macos) fn note_editors_mut(&mut self) -> &mut HashMap<String, Composer> {
        match &mut self.watching {
            Some(watch) if watch.notes.tab.is_some() => &mut watch.notes.editors,
            _ => &mut self.note_editors,
        }
    }

    /// The tab whose notes the window shows.
    pub(in crate::macos) fn notes_tab(&self) -> Option<Tab> {
        match self.watched_notes() {
            Some(notes) => notes.tab.clone(),
            None => self.frame.active().map(|entry| entry.tab.clone()),
        }
    }

    /// Whether the person picks or writes on the watched tab, or is about to.
    pub(in crate::macos) fn annotating_watched(&self) -> bool {
        self.watched_notes().is_some_and(|notes| {
            let picker = |tab| notes.frame.notes().picker(tab);
            notes.arming || notes.tab.as_ref().and_then(picker).is_some()
        })
    }

    /// Why the person cannot annotate the tab on show, if so.
    pub(in crate::macos) fn annotate_blocked(&self) -> Option<&'static str> {
        const COVERED: &str = "Show the page to annotate it";
        if self.viewer.is_some() {
            return Some(COVERED);
        }
        let Some(watch) = &self.watching else {
            // A pick would go to the window's own tab, out of sight behind it.
            if self.showing.is_some() {
                return Some("Annotate does not work in an agent's WebKit tab yet");
            }
            let covered = self.home.is_some()
                || self.frame.shows_new_tab()
                || self.settings_open()
                || self.history_open();
            return covered.then_some(COVERED);
        };
        if watch.server.is_some() {
            return Some("Annotate does not work in a tab on a server");
        }
        let held = if watch.personal {
            let access = self.personal.access(&watch.tab);
            access.is_some_and(|access| access.held)
        } else {
            watch.driving
        };
        held.then_some("Hand back control before annotating")
    }

    /// Whether the toolbar offers notes for what the window shows: not for an
    /// isolated session, which the service never hears of, and not for a
    /// server's tab, whose service would keep them.
    pub(in crate::macos) fn takes_notes(&self) -> bool {
        self.watching.is_none() || self.watched_notes().is_some()
    }

    pub(in crate::macos) fn act_on_notes(
        &mut self,
        action: NotesAction,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.watched_notes().is_none() {
            let adding = match &action {
                NotesAction::Queue { tab, .. } => Some(tab.0.clone()),
                _ => None,
            };
            let sent = self.send(Action::Notes(action), cx);
            let editor = adding.and_then(|tab| self.note_editors.get_mut(&tab));
            if let Some(editor) = editor.filter(|_| sent) {
                editor.settle(true);
            }
            return sent;
        }
        let arming = action.picks();
        if !self.run_notes(arming, cx) {
            return false;
        }
        let adding = matches!(action, NotesAction::Queue { .. });
        let words = self.unfinished_note().filter(|_| adding);
        let settles = adding || matches!(action, NotesAction::Discard(_));
        let Some(watch) = &mut self.watching else {
            return false;
        };
        let commands = watch.notes.commands.as_ref();
        if commands.is_none_or(|commands| commands.send(NotesCommand::Act(action)).is_err()) {
            return false;
        }
        let notes = &mut watch.notes;
        notes.arming |= arming;
        let editor = notes.tab.as_ref();
        let editor = editor.and_then(|tab| notes.editors.get_mut(&tab.0));
        if let Some(editor) = editor.filter(|_| settles) {
            editor.settle(true);
            notes.adding = words;
        }
        self.error = None;
        cx.notify();
        true
    }

    /// Starts the watched tab's notes unless they run already, or the person
    /// never annotated the personal tab on show.
    pub(in crate::macos) fn start_watched_notes(&mut self, cx: &mut Context<Self>) -> bool {
        self.run_notes(false, cx)
    }

    /// With `annotate`, also for a personal tab without notes yet.
    fn run_notes(&mut self, annotate: bool, cx: &mut Context<Self>) -> bool {
        let Some(watch) = &self.watching else {
            return false;
        };
        let Some(tab) = watch.notes.tab.clone() else {
            return false;
        };
        let running = watch.notes.commands.as_ref();
        if running.is_some_and(|commands| !commands.is_closed()) {
            return true;
        }
        let slot = watch.slot.clone();
        let session = if watch.personal {
            let own = watch.tab.clone();
            if !annotate && !self.personal.noted.contains(&own) {
                return false;
            }
            let (known, answer) = oneshot::channel();
            if !self.annotate_personal(own, known, cx) {
                return false;
            }
            Session::Asked(answer)
        } else {
            Session::Known(watch.session.clone(), watch.created_ms)
        };
        let (commands, received) = mpsc::unbounded_channel();
        if let Some(watch) = &mut self.watching {
            watch.notes.commands = Some(commands);
        }
        let start = NotesStart {
            session,
            tab,
            slot,
            commands: received,
        };
        self.send(start, cx)
    }

    pub(in crate::macos) fn watched_notes_update(
        &mut self,
        slot: &Arc<FrameSlot>,
        update: watched_notes::Update,
        cx: &mut Context<Self>,
    ) {
        let watching = self.watching.as_ref();
        if watching.is_none_or(|watch| !Arc::ptr_eq(&watch.slot, slot)) {
            let taken = update.done != Done::Ended && update.error.is_none();
            self.unfinished.answered(slot, update.done, taken);
            cx.notify();
            return;
        }
        let words = self.unfinished_note();
        let Some(watch) = &mut self.watching else {
            return;
        };
        let watched_notes::Update { frame, error, done } = update;
        let notes = &mut watch.notes;
        let id = notes.tab.as_ref().map_or("", |tab| &tab.0);
        if matches!(done, Done::Annotate | Done::Ended) {
            notes.arming = false;
        }
        // The page left, the tab closed or the connection ended: the editor
        // goes, but not its words.
        let gone = !frame.notes().annotations.contains_key(id);
        if let Some(words) = words.filter(|_| gone) {
            self.unfinished.lose(words);
        }
        let unanswered = done == Done::Ended;
        let adding = notes.adding.take_if(|_| unanswered || done == Done::Add);
        if gone {
            if let Some(words) = adding.filter(|_| unanswered || error.is_some()) {
                self.unfinished.lose(Words {
                    unanswered,
                    ..words
                });
            }
        } else if (done == Done::Add || error.is_some())
            && notes.adding.is_none()
            && let Some(editor) = notes.editors.get_mut(id)
        {
            editor.settle(false);
        }
        // Drafts of an earlier watch, in its first frame, are not new.
        let connected = notes.frame.active().is_some();
        notes
            .editors
            .retain(|id, _| frame.notes().annotations.contains_key(id));
        let panel = notes.ui.get_or_insert_with(|| NotesPanel::new(cx));
        let (drafted, lost) = panel.sync(&notes.frame, &frame, cx);
        self.notes_visible |= drafted && connected;
        let lost = match done {
            Done::Edit if error.is_none() => None,
            Done::Edit => lost.map(|unsent| Unsent {
                pending: false,
                ..unsent
            }),
            _ => lost,
        };
        self.unfinished.lose_edit(lost);
        // Escape ends a pick without the window, whose last word on it goes too.
        let picks = |frame: &Notes| {
            let tab = notes.tab.as_ref();
            tab.is_some_and(|tab| frame.notes().picker(tab).is_some())
        };
        let over = picks(&notes.frame) && !picks(&frame);
        notes.frame = frame;
        if over && error.is_none() {
            self.error = None;
        }
        if done == Done::Edit {
            panel
                .view
                .update(cx, |view, cx| view.finish_edit(error, cx));
        } else if done == Done::Group {
            panel
                .view
                .update(cx, |view, cx| view.finish_group(error, cx));
        } else if error.is_some() {
            self.error = error;
        }
        if done == Done::Ended {
            panel.view.update(cx, |view, cx| view.end_group_request(cx));
        }
        self.sync_share_notice();
        cx.notify();
    }

    /// The words in the watched tab's note editor, unless the person is
    /// through with them.
    fn unfinished_note(&self) -> Option<Words> {
        let notes = self.watched_notes()?;
        let editor = notes.editors.get(&notes.tab.as_ref()?.0)?;
        Some(Words {
            of: Writing::Note,
            unanswered: false,
            page: self
                .personal_url()
                .or_else(|| self.watched_url())
                .filter(|url| !url.is_empty())
                .unwrap_or("a page")
                .to_owned(),
            text: editor.unfinished()?,
        })
    }

    /// Keeps the words of an unfinished note, edit or reply in the window: the
    /// watch that holds them is about to end.
    pub(in crate::macos) fn keep_unfinished_note(&mut self, cx: &gpui::App) {
        let words = self.unfinished_note();
        let Some(watch) = &mut self.watching else {
            return;
        };
        if let Some(adding) = watch.notes.adding.take() {
            self.unfinished.adding.push((watch.slot.clone(), adding));
        } else if let Some(words) = words {
            self.unfinished.lose(words);
        }
        let panel = watch.notes.ui.as_ref();
        let Some(unsent) = panel.and_then(|panel| panel.view.read(cx).unsent_edit(cx)) else {
            return;
        };
        if unsent.pending {
            self.unfinished
                .adding
                .push((watch.slot.clone(), unsent.into()));
        } else {
            self.unfinished.lose(unsent.into());
        }
    }

    /// The words that no note has, until dismissed.
    pub(in crate::macos) fn lost_notes(&self, cx: &mut Context<Self>) -> Option<gpui::Div> {
        if self.unfinished.lost.is_empty() {
            return None;
        }
        let rows = self.unfinished.lost.iter().map(|(id, lost)| {
            let id = *id;
            let text = lost.text.clone();
            div()
                .flex()
                .items_center()
                .gap_2()
                .px_4()
                .py_2()
                .child(div().flex_1().min_w_0().child(lost.notice()))
                .child(
                    Button::new(("copy-lost-note", id))
                        .small()
                        .outline()
                        .label("Copy")
                        .on_click(move |_, _, cx| {
                            cx.write_to_clipboard(gpui::ClipboardItem::new_string(text.clone()));
                        }),
                )
                .child(
                    Button::new(("dismiss-lost-note", id))
                        .small()
                        .ghost()
                        .label("Dismiss")
                        .on_click(cx.listener(move |shell, _, _, cx| {
                            shell.unfinished.lost.retain(|(other, _)| *other != id);
                            cx.notify();
                        })),
                )
        });
        let theme = cx.theme();
        Some(
            div()
                .text_sm()
                .text_color(theme.danger)
                .bg(theme.muted)
                .children(rows.collect::<Vec<_>>()),
        )
    }

    /// Where the pointer in the frame goes while the person annotates.
    pub(in crate::macos) fn picker_pointer(&self, window: &Window) -> Option<Pointer> {
        let notes = self.watched_notes()?;
        let (commands, tab) = (notes.commands.clone()?, notes.tab.clone()?);
        self.annotating_watched().then(|| Pointer {
            commands,
            gestures: notes.gestures.clone(),
            tab,
            escape: self.focus.is_focused(window),
        })
    }
}

#[cfg(test)]
mod tests {
    use gpui::{Modifiers, TestAppContext, VisualTestContext, WindowHandle};

    use super::*;
    use crate::NotesFrame;
    use crate::macos::personal::Page;

    const PAGE: &str = "http://a.test/";

    fn noted(tab: &str) -> Notes {
        let note = serde_json::json!({
            "note": "n1", "tab": tab, "url": PAGE, "revision": 1, "ref": "e1",
            "element": {"origin": PAGE, "nonce": "fixture", "text": "button"},
            "text": "Darker", "request_revision": 1, "round": 1, "status": "open",
        });
        let mut frame = Notes::default();
        frame.opened(Tab(tab.into()));
        frame.notes = NotesFrame::for_panel_test(vec![serde_json::from_value(note).unwrap()], None);
        frame
    }

    fn shell(cx: &mut TestAppContext) -> (WindowHandle<Shell>, impl Sized + use<>) {
        cx.update(crate::ui::init);
        let (actions, commands) = mpsc::channel(8);
        let window = cx.add_window(|window, cx| {
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });
        let (requests, asked) = mpsc::channel(16);
        window
            .update(cx, |shell, _, _| {
                shell.connected = true;
                shell.personal.requests = Some(requests);
                for tab in ["t1", "t2"] {
                    shell.personal.tabs.push(Page::new(Tab(tab.into())));
                }
            })
            .unwrap();
        (window, (commands, asked))
    }

    /// Adds to the text of the note in the panel.
    fn edit(window: WindowHandle<Shell>, cx: &mut TestAppContext) {
        let mut window = VisualTestContext::from_window(window.into(), cx);
        window.run_until_parked();
        let at = window.debug_bounds("note-edit-n1").expect("Edit").center();
        window.simulate_click(at, Modifiers::none());
        window.run_until_parked();
        window.simulate_input(", please");
        window.run_until_parked();
    }

    /// The person edits the note of the personal tab `t1`. Returns its watch.
    fn edit_personal(window: WindowHandle<Shell>, cx: &mut TestAppContext) -> Arc<FrameSlot> {
        let slot = window
            .update(cx, |shell, window, cx| {
                shell.select_personal(Tab("t1".into()), window, cx);
                shell.notes_visible = true;
                let slot = shell.watching.as_ref().unwrap().slot.clone();
                let tab = shell.notes_tab().unwrap();
                shell.watched_notes_update(&slot, update(noted(&tab.0), None, Done::Other), cx);
                slot
            })
            .unwrap();
        edit(window, cx);
        slot
    }

    fn update(frame: Notes, error: Option<&str>, done: Done) -> watched_notes::Update {
        watched_notes::Update {
            frame,
            error: error.map(Into::into),
            done,
        }
    }

    fn lost(shell: &Shell) -> Vec<String> {
        let lost = shell.unfinished.lost.iter();
        lost.map(|(_, words)| words.notice()).collect()
    }

    fn unsaved() -> [String; 1] {
        [format!(
            "Your edit of a note on {PAGE} was not saved: Darker, please"
        )]
    }

    fn with_status(tab: &str, status: clast_browser_sdk::NoteStatus) -> Notes {
        let mut frame = noted(tab);
        let mut notes = frame.notes().items().to_vec();
        notes[0].status = status;
        frame.notes = NotesFrame::for_panel_test(notes, None);
        frame
    }

    fn drafted(tab: &str) -> Notes {
        with_status(tab, clast_browser_sdk::NoteStatus::Draft)
    }

    fn unread(tab: &str) -> Notes {
        let mut frame = noted(tab);
        frame.notes = NotesFrame::unread_for_test();
        frame
    }

    /// #742: the code still works after Send, but the notes are not private.
    #[gpui::test]
    fn send_leaves_only_the_code_in_the_notice(cx: &mut TestAppContext) {
        use crate::{PERSONAL_COPIED, SHARE_COPIED, share_notice};

        let (window, _ends) = shell(cx);
        window
            .update(cx, |shell, window, cx| {
                let own = Tab("t1".into());
                let changed = crate::macos::Update::Changed;
                shell.update(changed(drafted("t1")), window, cx);
                shell.notice = Some(share_notice(SHARE_COPIED, 1));
                shell.share_notice_tab = Some(own.clone());
                shell.update(changed(drafted("t1")), window, cx);
                assert_eq!(shell.notice, Some(share_notice(SHARE_COPIED, 1)));
                shell.update(changed(noted("t1")), window, cx);
                assert_eq!(shell.notice.as_deref(), Some(SHARE_COPIED));
                assert_eq!(shell.share_notice_tab, Some(own));

                let page = Tab("t2".into());
                let private = Some(share_notice(PERSONAL_COPIED, 1));
                shell.notice = private.clone();
                shell.share_notice_tab = None;
                shell.personal.share_notice = Some(page.clone());
                // Another tab's notes say nothing of this one's.
                for (shown, frame, notice) in [
                    ("t1", noted as fn(&str) -> Notes, private.as_deref()),
                    ("t2", |_| Notes::default(), private.as_deref()),
                    ("t2", unread, private.as_deref()),
                    ("t2", drafted, private.as_deref()),
                    // They were sent while another tab was on show.
                    ("t2", noted, Some(PERSONAL_COPIED)),
                ] {
                    shell.select_personal(Tab(shown.into()), window, cx);
                    let slot = shell.watching.as_ref().unwrap().slot.clone();
                    let frame = frame(&shell.notes_tab().unwrap().0);
                    shell.watched_notes_update(&slot, update(frame, None, Done::Other), cx);
                    assert_eq!(shell.notice.as_deref(), notice, "{shown}");
                }
            })
            .unwrap();
    }

    #[gpui::test]
    fn another_tab_leaves_the_words_of_an_unsaved_edit(cx: &mut TestAppContext) {
        let (window, _ends) = shell(cx);
        edit_personal(window, cx);
        window
            .update(cx, |shell, window, cx| {
                assert_eq!(lost(shell), [""; 0]);
                shell.select_personal(Tab("t2".into()), window, cx);
                assert_eq!(lost(shell), unsaved());
                // Nothing was being written there.
                shell.stop_watching(cx);
                assert_eq!(lost(shell), unsaved());
            })
            .unwrap();
    }

    #[gpui::test]
    fn an_edit_whose_notes_ended_leaves_its_words(cx: &mut TestAppContext) {
        let (window, _ends) = shell(cx);
        let slot = edit_personal(window, cx);
        window
            .update(cx, |shell, window, cx| {
                // The service stops: the personal tab stays, its notes do not.
                shell.disconnect(Some("The service stopped.".into()), window, cx);
                assert!(shell.personal_tab().is_some());
                let ended = update(Notes::default(), None, Done::Ended);
                shell.watched_notes_update(&slot, ended, cx);
                assert_eq!(lost(shell), unsaved());
            })
            .unwrap();
    }

    #[gpui::test]
    fn a_reply_whose_notes_ended_leaves_its_words(cx: &mut TestAppContext) {
        let (window, _ends) = shell(cx);
        let slot = window
            .update(cx, |shell, window, cx| {
                shell.select_personal(Tab("t1".into()), window, cx);
                shell.notes_visible = true;
                let slot = shell.watching.as_ref().unwrap().slot.clone();
                let tab = shell.notes_tab().unwrap();
                let answered = with_status(&tab.0, clast_browser_sdk::NoteStatus::Answered);
                shell.watched_notes_update(&slot, update(answered, None, Done::Other), cx);
                slot
            })
            .unwrap();
        let mut panel = VisualTestContext::from_window(window.into(), cx);
        panel.run_until_parked();
        let reply = panel.debug_bounds("note-reply-n1").expect("Reply");
        panel.simulate_click(reply.center(), Modifiers::none());
        panel.run_until_parked();
        panel.simulate_input("Darker still");
        panel.run_until_parked();
        window
            .update(cx, |shell, _, cx| {
                let ended = update(Notes::default(), None, Done::Ended);
                shell.watched_notes_update(&slot, ended, cx);
                assert_eq!(
                    lost(shell),
                    [format!(
                        "Your reply to a note on {PAGE} was not sent: Darker still"
                    )]
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn the_windows_own_edit_leaves_its_words_when_the_service_stops(cx: &mut TestAppContext) {
        let (window, _ends) = shell(cx);
        window
            .update(cx, |shell, window, cx| {
                shell.update(crate::macos::Update::Changed(noted("t1")), window, cx);
                shell.notes_visible = true;
                cx.notify();
            })
            .unwrap();
        edit(window, cx);
        window
            .update(cx, |shell, window, cx| {
                shell.disconnect(None, window, cx);
                assert_eq!(lost(shell), unsaved());
            })
            .unwrap();
    }

    #[gpui::test]
    fn a_watch_that_cannot_start_leaves_the_edit_open(cx: &mut TestAppContext) {
        let (window, _ends) = shell(cx);
        edit_personal(window, cx);
        window
            .update(cx, |shell, _, cx| {
                while shell.send(crate::macos::Command::Discover, cx) {}
                shell.watch_tab("w9".into(), Tab("t9".into()), "Agent".into(), cx);
                assert!(shell.personal_tab().is_some());
                assert_eq!(lost(shell), [""; 0]);
                let panel = shell.notes_view().unwrap().read(cx);
                assert_eq!(panel.unsent(cx).as_deref(), Some("Darker, please"));
            })
            .unwrap();
    }

    #[gpui::test]
    fn a_saved_edit_leaves_the_keys_to_the_window(cx: &mut TestAppContext) {
        let (window, _ends) = shell(cx);
        let slot = edit_personal(window, cx);
        let focused = |cx: &mut TestAppContext| {
            let focused = |shell: &mut Shell, window: &mut Window, _: &mut Context<Shell>| {
                shell.focus.is_focused(window)
            };
            window.update(cx, focused).unwrap()
        };
        assert!(!focused(cx), "the editor has them");
        window
            .update(cx, |shell, _, cx| {
                let view = shell.notes_view().unwrap().clone();
                view.update(cx, |view, cx| view.edit_dispatched(true, cx));
                let tab = shell.notes_tab().unwrap();
                let saved = update(noted(&tab.0), None, Done::Edit);
                shell.watched_notes_update(&slot, saved, cx);
                cx.notify();
            })
            .unwrap();
        cx.run_until_parked();
        assert!(focused(cx));
    }

    #[gpui::test]
    fn an_edit_being_saved_is_lost_only_if_the_service_does_not_take_it(cx: &mut TestAppContext) {
        let unsure = unsaved()[0].replace("was not saved", "may not have been saved");
        for leaves in [true, false] {
            for (error, done, left) in [
                (None, Done::Edit, vec![]),
                (Some("refused"), Done::Edit, unsaved().to_vec()),
                (None, Done::Ended, vec![unsure.clone()]),
            ] {
                let (window, _ends) = shell(cx);
                let slot = edit_personal(window, cx);
                window
                    .update(cx, |shell, _, cx| {
                        let view = shell.notes_view().unwrap().clone();
                        view.update(cx, |view, cx| view.edit_dispatched(true, cx));
                        if leaves {
                            shell.stop_watching(cx);
                            // The answer to an Add says nothing of the edit.
                            let added = update(Notes::default(), None, Done::Add);
                            shell.watched_notes_update(&slot, added, cx);
                        }
                        assert_eq!(lost(shell), [""; 0]);
                        let answer = update(Notes::default(), error, done);
                        shell.watched_notes_update(&slot, answer, cx);
                        assert_eq!(lost(shell), left);
                        assert!(shell.unfinished.adding.is_empty());
                    })
                    .unwrap();
            }
        }
    }
}
