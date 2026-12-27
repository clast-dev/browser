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
use crate::ui::notes::NotesView;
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
    Known(String),
    /// Of a personal tab, once the service knows it.
    Asked(oneshot::Receiver<String>),
}

/// Starts the notes of a watched tab.
pub(in crate::macos) struct NotesStart {
    session: Session,
    tab: Tab,
    slot: Arc<FrameSlot>,
    commands: mpsc::UnboundedReceiver<NotesCommand>,
}

/// Words of notes that were not added, by the window's own count.
#[derive(Default)]
pub(in crate::macos) struct Unfinished {
    /// Being added while their watch ended: its worker still answers.
    adding: Vec<(Arc<FrameSlot>, Words)>,
    /// Shown until the person dismisses them.
    lost: Vec<(u64, Words)>,
    next: u64,
}

struct Words {
    /// The address of the page they were written on.
    page: String,
    text: String,
}

impl Unfinished {
    fn lose(&mut self, words: Words) {
        self.next += 1;
        self.lost.push((self.next, words));
    }

    /// The worker of a watch that ended added its note, or did not.
    fn answered(&mut self, slot: &Arc<FrameSlot>, added: bool) {
        let ours = |(from, _): &mut (Arc<FrameSlot>, Words)| Arc::ptr_eq(from, slot);
        let words: Vec<_> = self.adding.extract_if(.., ours).collect();
        if !added {
            words.into_iter().for_each(|(_, words)| self.lose(words));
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
        let endpoint = endpoint.clone();
        let (session, tab, commands) = (self.session, self.tab, self.commands);
        tokio::spawn(async move {
            let session = match session {
                Session::Known(session) => session,
                Session::Asked(answer) => match answer.await {
                    Ok(session) => session,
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
            watched_notes::run(endpoint, session, tab, commands, updates, wrap).await;
        });
    }
}

/// The person's pointer in the frame while they annotate: it goes to the
/// picker, and their keys stay with the window.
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
            if event.keyCode() != ESCAPE || writing || !self.escape {
                return false;
            }
            let discard = NotesAction::Discard(self.tab.clone());
            return self.commands.send(NotesCommand::Act(discard)).is_ok();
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
                DriveInput::Click { x, y, count: 1 }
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
        let held = if watch.personal {
            let access = self.personal.access(&watch.tab);
            access.is_some_and(|access| access.held)
        } else {
            watch.driving
        };
        held.then_some("Hand back control before annotating")
    }

    /// Whether the toolbar offers notes for what the window shows: not for an
    /// isolated session, which the service never hears of.
    pub(in crate::macos) fn takes_notes(&self) -> bool {
        self.personal_tab().is_none() || self.watched_notes().is_some()
    }

    pub(in crate::macos) fn act_on_notes(
        &mut self,
        action: NotesAction,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.watched_notes().is_none() {
            return self.send(Action::Notes(action), cx);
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
            editor.settled = true;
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
            Session::Known(watch.session.clone())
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
            if matches!(update.done, Done::Add | Done::Ended) {
                let added = update.done == Done::Add && update.error.is_none();
                self.unfinished.answered(slot, added);
                cx.notify();
            }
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
        let answered = matches!(done, Done::Add | Done::Ended);
        let adding = notes.adding.take_if(|_| answered);
        if let Some(words) = adding.filter(|_| done == Done::Ended || error.is_some()) {
            if gone {
                self.unfinished.lose(words);
            } else if let Some(editor) = notes.editors.get_mut(id) {
                editor.settled = false;
            }
        }
        // Drafts of an earlier watch, in its first frame, are not new.
        let connected = notes.frame.active().is_some();
        notes
            .editors
            .retain(|id, _| frame.notes().annotations.contains_key(id));
        let panel = notes.ui.get_or_insert_with(|| NotesPanel::new(cx));
        if panel.sync(&notes.frame, &frame, cx) && connected {
            self.notes_visible = true;
        }
        notes.frame = frame;
        if done == Done::Edit {
            panel
                .view
                .update(cx, |view, cx| view.finish_edit(error, cx));
        } else if error.is_some() {
            self.error = error;
        }
        cx.notify();
    }

    /// The words in the watched tab's note editor, unless the person is
    /// through with them.
    fn unfinished_note(&self) -> Option<Words> {
        let notes = self.watched_notes()?;
        let editor = notes.editors.get(&notes.tab.as_ref()?.0)?;
        Some(Words {
            page: self
                .personal_url()
                .or_else(|| self.watched_url())
                .filter(|url| !url.is_empty())
                .unwrap_or("a page")
                .to_owned(),
            text: editor.unfinished()?,
        })
    }

    /// Keeps the words of an unfinished note in the window: the watch that
    /// holds them is about to end.
    pub(in crate::macos) fn keep_unfinished_note(&mut self) {
        let words = self.unfinished_note();
        let Some(watch) = &mut self.watching else {
            return;
        };
        if let Some(adding) = watch.notes.adding.take() {
            self.unfinished.adding.push((watch.slot.clone(), adding));
        } else if let Some(words) = words {
            self.unfinished.lose(words);
        }
    }

    /// The words of notes that were not added, until dismissed.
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
                .child(div().flex_1().min_w_0().child(format!(
                    "Your note on {} was not added: {}",
                    lost.page, lost.text
                )))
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
