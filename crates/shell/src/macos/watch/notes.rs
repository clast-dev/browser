//! The notes of a watched agent tab in the window (#352): what the panel and
//! the editor show, and the worker that serves them, started by the first
//! Annotate or once the Notes panel shows.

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
    /// How often they scrolled. A target's box is known only until then.
    scrolls: Cell<u64>,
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
}

impl WatchedNotes {
    pub(in crate::macos) fn arming(&self) -> bool {
        self.arming
    }

    /// How often the person scrolled the page while annotating.
    pub(in crate::macos) fn scrolls(&self) -> u64 {
        self.gestures.scrolls.get()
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
            endpoint, session, tab, commands, updates, wrap,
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
                let scrolls = &self.gestures.scrolls;
                scrolls.set(scrolls.get() + 1);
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
        let start = NotesStart {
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

    /// Keeps the words of an unfinished note as a private draft: the watch
    /// that holds them is about to end.
    pub(super) fn keep_unfinished_note(&self) {
        let Some(watch) = &self.watching else {
            return;
        };
        let editor = watch.notes.ui.editors.get(&watch.tab.0);
        if let Some(text) = editor.and_then(|editor| editor.unfinished())
            && let Some(commands) = &watch.notes.commands
        {
            let tab = watch.tab.clone();
            let _ = commands.send(NotesCommand::Act(NotesAction::Queue { tab, text }));
        }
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
