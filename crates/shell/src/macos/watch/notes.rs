//! The notes of a watched agent tab in the window (#352): what the panel and
//! the editor show, and the worker that serves them, started by the first
//! Annotate or once the Notes panel shows.

use gpui::{div, prelude::*};
use gpui_component::{
    ActiveTheme as _, Sizable as _,
    button::{Button, ButtonVariants as _},
};

use super::*;
use crate::macos::notes::NotesUi;
use crate::watched_notes::{self, Command as NotesCommand, Done};
use crate::{Action, Frame as Notes, NotesAction};

#[derive(Default)]
pub(in crate::macos) struct WatchedNotes {
    pub(in crate::macos) frame: Notes,
    pub(in crate::macos) ui: NotesUi,
    commands: Option<mpsc::UnboundedSender<NotesCommand>>,
    /// An Annotate the worker has not answered yet.
    arming: bool,
    gestures: Rc<Gestures>,
}

/// What the person's pointer did in the frame while they annotate.
#[derive(Default)]
struct Gestures {
    /// The button went down in the frame: the rest of the press is no
    /// drag of the window's, such as a sidebar's edge.
    pressed: Cell<bool>,
}

/// Starts the notes of a watched tab.
pub(in crate::macos) struct NotesStart {
    session: String,
    tab: Tab,
    slot: Arc<FrameSlot>,
    commands: mpsc::UnboundedReceiver<NotesCommand>,
    saving: Vec<oneshot::Receiver<()>>,
}

/// Words of notes whose watch ended before they were added.
#[derive(Default)]
pub(in crate::macos) struct Unfinished {
    /// Being saved as private drafts, by the watch they come from.
    saving: Vec<(Arc<FrameSlot>, Lost)>,
    /// What a new watch waits for before it lists the notes.
    waits: Vec<oneshot::Receiver<()>>,
    /// Not saved: shown until the person dismisses them.
    pub(in crate::macos) lost: Vec<Lost>,
}

#[derive(Clone)]
pub(in crate::macos) struct Lost {
    /// The address of the page they were written on.
    pub(in crate::macos) page: String,
    pub(in crate::macos) text: String,
}

impl Unfinished {
    /// The watch of `slot` is through: what it did not save is lost.
    fn ended(&mut self, slot: &Arc<FrameSlot>) {
        let lost = self
            .saving
            .extract_if(.., |(from, _)| Arc::ptr_eq(from, slot));
        self.lost.extend(lost.map(|(_, lost)| lost));
    }
}

impl WatchedNotes {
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
        tokio::spawn(watched_notes::run(
            endpoint,
            session,
            tab,
            commands,
            self.saving,
            updates,
            wrap,
        ));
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
    /// The watched agent tab's notes, which the window shows in place of
    /// those of its own page.
    pub(in crate::macos) fn watched_notes(&self) -> Option<&WatchedNotes> {
        let watching = self.watching.as_ref().filter(|watch| !watch.personal);
        watching.map(|watch| &watch.notes)
    }

    /// The tabs and notes the Notes panel shows: those of the watched
    /// agent's workspace, else the window's own.
    pub fn notes_frame(&self) -> &Notes {
        self.watched_notes()
            .map_or(&self.frame, |notes| &notes.frame)
    }

    pub(in crate::macos) fn notes_ui(&self) -> &NotesUi {
        self.watched_notes().map_or(&self.notes, |notes| &notes.ui)
    }

    pub(in crate::macos) fn notes_ui_mut(&mut self) -> &mut NotesUi {
        match &mut self.watching {
            Some(watch) if !watch.personal => &mut watch.notes.ui,
            _ => &mut self.notes,
        }
    }

    /// The tab whose notes the window shows.
    pub(in crate::macos) fn notes_tab(&self) -> Option<Tab> {
        match &self.watching {
            Some(watch) if !watch.personal => Some(watch.tab.clone()),
            _ => self.frame.active().map(|entry| entry.tab.clone()),
        }
    }

    /// Whether the person picks or writes on the watched tab, or is about to.
    pub(in crate::macos) fn annotating_watched(&self) -> bool {
        self.watching.as_ref().is_some_and(|watch| {
            watch.notes.arming || watch.notes.frame.notes().picker(&watch.tab).is_some()
        })
    }

    pub(in crate::macos) fn act_on_notes(
        &mut self,
        action: NotesAction,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.watched_notes().is_none() {
            return self.send(Action::Notes(action), cx);
        }
        if !self.start_watched_notes(cx) {
            return false;
        }
        let arming = matches!(action, NotesAction::Annotate(_));
        let Some(watch) = &mut self.watching else {
            return false;
        };
        let commands = watch.notes.commands.as_ref();
        if commands.is_none_or(|commands| commands.send(NotesCommand::Act(action)).is_err()) {
            return false;
        }
        watch.notes.arming |= arming;
        self.error = None;
        cx.notify();
        true
    }

    /// Starts the watched tab's notes unless they run already.
    pub(in crate::macos) fn start_watched_notes(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(watch) = self.watching.as_mut().filter(|watch| !watch.personal) else {
            return false;
        };
        let running = watch.notes.commands.as_ref();
        if running.is_some_and(|commands| !commands.is_closed()) {
            return true;
        }
        let (commands, received) = mpsc::unbounded_channel();
        let saving = std::mem::take(&mut self.unfinished.waits);
        let start = NotesStart {
            saving,
            session: watch.session.clone(),
            tab: watch.tab.clone(),
            slot: watch.slot.clone(),
            commands: received,
        };
        watch.notes.commands = Some(commands);
        self.send(start, cx)
    }

    pub(in crate::macos) fn watched_notes_update(
        &mut self,
        slot: &Arc<FrameSlot>,
        update: watched_notes::Update,
        cx: &mut Context<Self>,
    ) {
        if update.done == Done::Kept {
            let saving = &mut self.unfinished.saving;
            saving.retain(|(from, _)| !Arc::ptr_eq(from, slot));
            return;
        }
        if update.done == Done::Ended {
            // Its editor goes with it, if the watch still runs.
            let watching = self.watching.as_ref();
            if watching.is_some_and(|watch| Arc::ptr_eq(&watch.slot, slot))
                && let Some(words) = self.unfinished_note()
            {
                self.unfinished.lost.push(words);
            }
            self.unfinished.ended(slot);
            cx.notify();
        }
        let Some(watch) = &mut self.watching else {
            return;
        };
        if !Arc::ptr_eq(&watch.slot, slot) {
            return;
        }
        let watched_notes::Update { frame, error, done } = update;
        let notes = &mut watch.notes;
        if matches!(done, Done::Annotate | Done::Ended) {
            notes.arming = false;
        }
        // Drafts of an earlier watch, in its first frame, are not new.
        let connected = notes.frame.active().is_some();
        if notes.ui.sync(&notes.frame, &frame, cx) && connected {
            self.notes.visible = true;
        }
        notes.frame = frame;
        if done == Done::Edit {
            notes.ui.finish_edit(error, cx);
        } else if error.is_some() {
            self.error = error;
        }
        cx.notify();
    }

    /// The words in the watched tab's note editor.
    fn unfinished_note(&self) -> Option<Lost> {
        let watch = self.watching.as_ref()?;
        let editor = watch.notes.ui.editors.get(&watch.tab.0)?;
        Some(Lost {
            page: self.watched_url().unwrap_or_default().to_owned(),
            text: editor.unfinished()?,
        })
    }

    /// Keeps the words of an unfinished note as a private draft: the watch
    /// that holds them is about to end.
    pub(in crate::macos) fn keep_unfinished_note(&mut self) {
        let Some(words) = self.unfinished_note() else {
            return;
        };
        let Some(watch) = &self.watching else {
            return;
        };
        let slot = watch.slot.clone();
        let (saved, wait) = oneshot::channel();
        let text = words.text.clone();
        let commands = watch.notes.commands.as_ref();
        let sent = commands.is_some_and(|commands| {
            let keep = NotesCommand::Keep { text, saved };
            commands.send(keep).is_ok()
        });
        self.unfinished.saving.push((slot.clone(), words));
        self.unfinished.waits.push(wait);
        if !sent {
            self.unfinished.ended(&slot);
        }
    }

    /// The words of notes that could not be saved, until dismissed.
    pub(in crate::macos) fn lost_notes(&self, cx: &mut Context<Self>) -> Option<gpui::Div> {
        if self.unfinished.lost.is_empty() {
            return None;
        }
        let rows = self
            .unfinished
            .lost
            .iter()
            .enumerate()
            .map(|(index, lost)| {
                let text = lost.text.clone();
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_4()
                    .py_2()
                    .child(div().flex_1().min_w_0().child(format!(
                        "Your note on {} was not saved: {}",
                        lost.page, lost.text
                    )))
                    .child(
                        Button::new(("copy-lost-note", index))
                            .small()
                            .outline()
                            .label("Copy")
                            .on_click(move |_, _, cx| {
                                cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                                    text.clone(),
                                ));
                            }),
                    )
                    .child(
                        Button::new(("dismiss-lost-note", index))
                            .small()
                            .ghost()
                            .label("Dismiss")
                            .on_click(cx.listener(move |shell, _, _, cx| {
                                shell.unfinished.lost.remove(index);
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
        let watch = self.watching.as_ref()?;
        let commands = watch.notes.commands.clone()?;
        self.annotating_watched().then(|| Pointer {
            commands,
            gestures: watch.notes.gestures.clone(),
            tab: watch.tab.clone(),
            escape: self.focus.is_focused(window),
        })
    }
}
