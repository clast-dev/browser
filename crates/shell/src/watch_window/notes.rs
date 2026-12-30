//! Notes on the watched Chromium tab: the shared panel, picking an element
//! with the person's pointer, and the editor for a new note beside it.
//! [`watched_notes`] serves them on a connection of its own, which takes the
//! tab while the person picks and writes.

use std::{cell::RefCell, future::poll_fn, rc::Rc, sync::LazyLock};

use clast_browser_sdk::{Bounds, DriveInput};
use gpui::{
    AnyElement, App, ClipboardItem, Context, Entity, FocusHandle, Focusable as _, Pixels,
    ScrollHandle, SharedString, Size, Subscription, Task, Window, canvas, div, prelude::*, px,
    relative, size,
};
use gpui_component::{
    ActiveTheme as _, Disableable as _, Selectable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    input::{Enter, Escape, Textarea, TextareaState, Undo},
};
use gpui_kit_assets::IconName;
use tokio::sync::{mpsc, watch};

use super::{WatchWindow, hint};
use crate::drive::view_rect;
use crate::notes::{TargetBox, composer_header};
use crate::ui::notes::{HandoverWay, NotesEvent, NotesFacts, NotesView, OpenCapture};
use crate::ui::viewer::{CaptureViewer, Captures, ViewerClosed};
use crate::ui::{leaves_on_tab, theme};
use crate::watched_notes::{self, Command, Done};
use crate::{Frame, NotesAction, PickerState};

const HEADER_LINE: f32 = 18.;
/// The editor's size at an interface size of 100%.
const EDITOR: [f32; 2] = [280., 114. + HEADER_LINE + 6.];
/// What the editor keeps free around itself, and beside its element.
const MARGIN: f32 = 8.;
const GAP: f32 = 10.;
/// The page's least height under a docked editor. With less, the editor goes
/// to its right and takes this share of the width.
const PAGE: f32 = 60.;
const RIGHT_SHARE: f32 = 0.62;

/// The panel beside the page, and a page area too narrow for both.
const PANEL: f32 = 320.;
const NARROW_BELOW: f32 = 600.;
/// A window lower than this gives notes the room of the address.
const LOW_BELOW: f32 = 320.;

/// Leaving the tab drops its notes' view, and these words with it.
const UNSENT: &str = "Finish or cancel your note before you leave this tab.";
const LOST: &str = "Dismiss the note that was not added before you leave this tab.";

/// Each worker that runs has one, and a grant to give back.
static WORKERS: LazyLock<watch::Sender<()>> = LazyLock::new(watch::Sender::default);

/// Waits until no worker runs.
pub(super) async fn workers_done() {
    WORKERS.closed().await;
}

/// `worker`, which counts as running until it ends in any way.
async fn counted(worker: impl Future<Output = ()>, _running: watch::Receiver<()>) {
    worker.await;
}

/// Where the editor for a new note is.
#[derive(Clone, Copy, PartialEq)]
enum Place {
    /// Over the page, from its top left corner.
    Beside([f32; 2]),
    Above,
    Right,
}

pub(super) struct Notes {
    pub(super) shown: bool,
    view: Entity<NotesView>,
    /// The panel goes while the person picks in a narrow window.
    scroll: ScrollHandle,
    /// Around the panel, and around the editor: their keys are not the page's.
    focus: [FocusHandle; 2],
    frame: Frame,
    /// To the worker, once Annotate or the panel started it.
    commands: Option<mpsc::UnboundedSender<Command>>,
    /// From it.
    updates: Option<Rc<RefCell<mpsc::Receiver<watched_notes::Update>>>>,
    /// An Annotate the worker has not answered yet.
    arming: bool,
    /// The reply in the panel gets the keys once the pick is over.
    back_to_reply: bool,
    /// What had the keys when the words in the panel were sent off.
    sent_from: Option<FocusHandle>,
    editor: Option<Editor>,
    /// The press of Enter that picked an element, until its release.
    pub(super) picker_enter_held: bool,
    /// The words of an Add the worker has not answered yet.
    adding: Option<SharedString>,
    /// Words of notes that were not added, until the person dismisses them.
    lost: Vec<SharedString>,
    pub(super) error: Option<String>,
    /// The room for the page and a docked editor, as last drawn.
    room: Size<Pixels>,
    viewer: Option<Viewer>,
    listener: Option<Task<()>>,
    _events: [Subscription; 2],
}

/// The words of a note that is not added yet.
struct Editor {
    input: Entity<TextareaState>,
    target: Option<TargetBox>,
    picks: u64,
    /// The words at each move to another element, which Undo goes back to
    /// before it undoes the move.
    boundaries: Vec<SharedString>,
    /// The person chose Add or Cancel.
    settled: bool,
    partly_added: bool,
}

struct Viewer {
    view: Entity<CaptureViewer>,
    /// The thumbnail that gets the focus back.
    origin: FocusHandle,
    _closed: Subscription,
}

impl Editor {
    fn unfinished(&self, cx: &App) -> Option<SharedString> {
        let text = self.input.read(cx).value();
        (!self.settled && !text.trim().is_empty()).then_some(text)
    }

    fn settle(&mut self, settled: bool, cx: &mut App) {
        self.settled = settled;
        self.input.update(cx, |input, cx| {
            input.set_readonly(settled || self.partly_added, cx)
        });
    }
}

impl Notes {
    pub(super) fn new(shown: bool, window: &Window, cx: &mut Context<WatchWindow>) -> Self {
        let view = cx.new(|_| {
            NotesView::new(
                Some(|text, window, cx| hint(text.to_owned().into(), window, cx)),
                None,
            )
        });
        let events = [
            cx.subscribe_in(&view, window, WatchWindow::notes_event),
            cx.observe(&view, |view, _, cx| {
                view.clear_unsent_notice(cx);
                cx.notify();
            }),
        ];
        Self {
            shown,
            view,
            scroll: ScrollHandle::new(),
            focus: [cx.focus_handle(), cx.focus_handle()],
            frame: Frame::default(),
            commands: None,
            updates: None,
            arming: false,
            back_to_reply: false,
            sent_from: None,
            editor: None,
            picker_enter_held: false,
            adding: None,
            lost: Vec::new(),
            error: None,
            room: Size::default(),
            viewer: None,
            listener: None,
            _events: events,
        }
    }

    /// Keys go to the panel, the editor or an open capture.
    pub(super) fn has_keys(&self, window: &Window, cx: &App) -> bool {
        self.viewer.is_some() || (self.focus.iter()).any(|focus| focus.contains_focused(window, cx))
    }

    pub(super) fn viewer_is_closed(&self) -> bool {
        self.viewer.is_none()
    }

    /// Ends choosing notes to link, wherever the keys are in the window.
    pub(super) fn cancel_link(&self, cx: &mut App) -> bool {
        self.view.update(cx, |view, cx| view.cancel_link(cx))
    }

    fn unsent(&self, cx: &App) -> Option<&'static str> {
        let editor = self.editor.as_ref();
        let writing = self.adding.is_some()
            || editor.is_some_and(|editor| editor.unfinished(cx).is_some())
            || self.view.read(cx).unsent(cx).is_some();
        let lost = (!self.lost.is_empty()).then_some(LOST);
        writing.then_some(UNSENT).or(lost)
    }
}

impl WatchWindow {
    fn picker(&self) -> Option<&PickerState> {
        self.notes.frame.notes().picker(&self.tab)
    }

    /// The person picks or writes, or is about to: the notes have the tab.
    pub(super) fn annotating(&self) -> bool {
        self.notes.arming || self.picker().is_some()
    }

    /// What the toolbar says of it.
    pub(super) fn annotating_status(&self) -> Option<&'static str> {
        match self.picker() {
            Some(PickerState::Picked { .. }) => Some("Writing a note"),
            Some(PickerState::Picking) => Some("Click an element"),
            _ => self.notes.arming.then_some("Starting the pick…"),
        }
    }

    fn annotate_blocked(&self, cx: &App) -> Option<&'static str> {
        if self.control.driving {
            return Some("Hand back control before annotating");
        }
        (!self.can_pick(cx)).then_some("Finish what you are doing on the page first")
    }

    /// The panel has no room beside the page, which it covers then. The page
    /// comes back while the person picks an element on it, or for its dialog.
    pub(super) fn notes_cover_page(&self, window: &Window) -> bool {
        self.notes.shown
            && !self.annotating()
            && (self.control.dialog.is_none() || self.ended.is_some())
            && self.is_narrow(window)
    }

    fn panel_is_drawn(&self, window: &Window) -> bool {
        self.notes.shown && (!self.is_narrow(window) || self.notes_cover_page(window))
    }

    /// The notes need the room of the address.
    pub(super) fn notes_need_room(&self, window: &Window) -> bool {
        self.is_low(window) && (self.annotating() || self.notes_cover_page(window))
    }

    /// Why the person has to stay on the tab, where they go on writing.
    pub(super) fn unsent_note(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<&'static str> {
        let unsent = self.notes.unsent(cx)?;
        let panel = self.notes.view.read(cx);
        let mut field = panel.edit_focus(cx).filter(|_| panel.unsent(cx).is_some());
        if field.is_some() {
            self.notes.shown = true;
            (self.notes.view).update(cx, |view, cx| view.reveal_edit(cx));
        }
        if field.is_some() && !self.panel_is_drawn(window) {
            // The page has the panel's place until its dialog is answered or
            // the pick ends, which can be now. The reply gets the keys then.
            field = None;
            let editor = self.notes.editor.as_ref();
            let writing = self.notes.adding.is_some()
                || editor.is_some_and(|editor| editor.unfinished(cx).is_some());
            let cancelling = self.picker() == Some(&PickerState::Cancelling);
            if self.annotating() && self.control.dialog.is_none() && !writing && !cancelling {
                self.notes.back_to_reply = true;
                self.cancel_pick(window, cx);
                return Some(unsent);
            }
        }
        if let Some(editor) = &self.notes.editor {
            field = Some(editor.input.focus_handle(cx));
        }
        if let Some(field) = field {
            self.focus_field(field, window, cx);
        }
        Some(unsent)
    }

    /// Gives `field` the keys, or has an open capture give them to it.
    fn focus_field(&mut self, field: FocusHandle, window: &mut Window, cx: &mut App) {
        match &mut self.notes.viewer {
            Some(viewer) => viewer.origin = field,
            None => field.focus(window, cx),
        }
    }

    pub(super) fn switch_note_keys(
        &mut self,
        event: &gpui::KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let key = &event.keystroke;
        let modifiers = key.modifiers;
        if key.key != "p"
            || !modifiers.control
            || !modifiers.alt
            || modifiers.shift
            || modifiers.platform
            || event.prefer_character_input
        {
            return false;
        }
        let Some(editor) = &self.notes.editor else {
            return false;
        };
        let editing = self.notes.focus[1].contains_focused(window, cx);
        if !editing && !self.focus.is_focused(window) {
            return false;
        }
        if !event.is_held {
            if editing {
                self.focus.focus(window, cx);
            } else {
                self.focus_field(editor.input.focus_handle(cx), window, cx);
            }
        }
        true
    }

    /// The pick is over: the reply it was for gets the keys back, unless a
    /// dialog of the page has the panel's place.
    fn focus_reply(&mut self, window: &mut Window, cx: &mut App) {
        let field = self.notes.view.read(cx).edit_focus(cx);
        if field.is_some() && !self.panel_is_drawn(window) {
            return;
        }
        // Not to a later reply, if this one is gone.
        let back = std::mem::take(&mut self.notes.back_to_reply);
        if let Some(field) = field.filter(|_| back) {
            self.focus_field(field, window, cx);
        }
    }

    /// A reply whose pick ended under a dialog waited for its place. It gets
    /// the keys unless the person has gone on elsewhere.
    pub(super) fn reply_after_dialog(&mut self, window: &mut Window, cx: &mut App) {
        if self.annotating() {
            return;
        }
        if self.focus.is_focused(window) {
            self.focus_reply(window, cx);
        } else {
            self.notes.back_to_reply = false;
        }
    }

    /// `field` is gone: an open capture gives its keys to the window instead.
    fn field_gone(&mut self, field: &FocusHandle) {
        if let Some(viewer) = &mut self.notes.viewer
            && viewer.origin == *field
        {
            viewer.origin = self.focus.clone();
        }
    }

    fn clear_unsent_notice(&mut self, cx: &App) {
        if [Some(UNSENT), Some(LOST)].contains(&self.stay_notice)
            && self.stay_notice != self.notes.unsent(cx)
        {
            self.clear_stay_notice();
        }
    }

    pub(super) fn start_notes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Notes stay on the computer that has the project.
        let Some(endpoint) = self.link.here().cloned() else {
            return;
        };
        let running = self.notes.commands.as_ref();
        if self.ended.is_some() || running.is_some_and(|commands| !commands.is_closed()) {
            return;
        }
        if self.notes.commands.is_some() {
            // The one before ended. It answered what it did before it closed.
            if let Some(updates) = self.notes.updates.take() {
                while let Ok(update) = { updates.borrow_mut().try_recv() } {
                    self.notes_update(update, window, cx);
                }
            }
            self.notes_ended(None, window, cx);
        }
        let (commands, mut received) = mpsc::unbounded_channel();
        let (updates, updated) = mpsc::channel(64);
        let (session, tab) = (self.link.session.clone(), self.tab.clone());
        let worker = async move {
            // It goes by the id alone (#1213).
            if let Err(error) = endpoint.driver().await {
                received.close();
                let ended = watched_notes::Update {
                    frame: Frame::default(),
                    error: Some(error.to_string()),
                    done: Done::Ended,
                };
                updates.send(ended).await.ok();
                return;
            }
            let service = endpoint.endpoint().clone();
            watched_notes::run(service, session, tab, received, updates, |update| update).await;
        };
        let worker = counted(worker, WORKERS.subscribe());
        self.link.tasks.spawn(worker);
        let updated = Rc::new(RefCell::new(updated));
        self.notes.updates = Some(updated.clone());
        self.notes.commands = Some(commands);
        self.notes.listener = Some(cx.spawn_in(window, async move |view, window| {
            while let Some(update) = poll_fn(|cx| updated.borrow_mut().poll_recv(cx)).await {
                let shown = view.update_in(window, |view, window, cx| {
                    view.notes_update(update, window, cx);
                });
                if shown.is_err() {
                    break;
                }
            }
        }));
    }

    /// The watch or its worker is over, and any pick with it. A worker that
    /// still runs answers what it has. The notes stay on show.
    pub(super) fn stop_notes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close_editor(window, cx);
        let notes = &mut self.notes;
        notes.commands = None;
        notes.arming = false;
        notes.frame.notes.end_picks();
        self.focus_reply(window, cx);
    }

    fn act_on_notes(
        &mut self,
        action: NotesAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.start_notes(window, cx);
        let notes = &mut self.notes;
        let arming = action.picks();
        let adding = matches!(action, NotesAction::Queue { .. });
        let settles = adding || matches!(action, NotesAction::Discard(_));
        let sent = (notes.commands.as_ref())
            .is_some_and(|commands| commands.send(Command::Act(action)).is_ok());
        if !sent {
            return false;
        }
        notes.arming |= arming;
        notes.error = None;
        if let Some(editor) = notes.editor.as_mut().filter(|_| settles) {
            notes.adding = editor.unfinished(cx).filter(|_| adding);
            // Nothing typed from now on would be in the note.
            editor.settle(true, cx);
        }
        self.clear_unsent_notice(cx);
        cx.notify();
        true
    }

    pub(super) fn start_pick(
        &mut self,
        action: NotesAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let for_reply = matches!(action, NotesAction::PickAgain { .. });
        if self.act_on_notes(action, window, cx) {
            self.notes.back_to_reply = for_reply;
            // The window has the keys: Escape ends the pick.
            self.focus.focus(window, cx);
        }
    }

    /// Escape and Cancel end the pick, and the words of its note go.
    pub(super) fn cancel_pick(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.act_on_notes(NotesAction::Discard(self.tab.clone()), window, cx);
    }

    /// Escape in the panel ends a pick, but no note that has its editor.
    fn escape_in_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.annotating() && self.notes.editor.is_none() {
            cx.stop_propagation();
            self.cancel_pick(window, cx);
        }
    }

    /// What helps with a dialog of the page while the notes have the tab.
    pub(super) fn dialog_advice(&self, cx: &App) -> &'static str {
        let editor = self.notes.editor.as_ref();
        if !self.annotating() {
            "Take control to answer."
        } else if editor.is_some_and(|editor| editor.unfinished(cx).is_some()) {
            "Copy your note and cancel it. Then take control to answer."
        } else {
            "Cancel the pick. Then take control to answer."
        }
    }

    /// Sends the person's pointer over the page to the picker while they
    /// annotate, else to the page.
    pub(super) fn point(&self, input: DriveInput) {
        match &self.notes.commands {
            Some(_) if self.annotating() && self.control.dialog.is_some() => {}
            Some(commands) if self.annotating() => {
                commands.send(Command::Input(input)).ok();
            }
            _ => self.input(input),
        }
    }

    fn notes_event(
        &mut self,
        view: &Entity<NotesView>,
        event: &NotesEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            NotesEvent::Act(action) if action.picks() => {
                self.start_pick(action.clone(), window, cx);
            }
            NotesEvent::Act(NotesAction::Discard(_)) => self.cancel_pick(window, cx),
            NotesEvent::Act(action) => {
                let sent = self.act_on_notes(action.clone(), window, cx);
                if action.submits_edit() {
                    self.notes.sent_from = window.focused(cx);
                    view.update(cx, |view, cx| view.edit_dispatched(sent, cx));
                } else if action.changes_group() {
                    view.update(cx, |view, cx| view.group_dispatched(sent, cx));
                }
            }
            NotesEvent::Handover(target, HandoverWay::Send) => {
                if let Some(tab) = target.tab.clone() {
                    self.act_on_notes(NotesAction::Send(tab), window, cx);
                }
            }
            NotesEvent::OpenCapture(capture) => self.open_viewer(capture, window, cx),
            NotesEvent::FocusField(field) => self.focus_field(field.clone(), window, cx),
            // The facts offer none of these: an agent's own tab has no code
            // for another one, and a watch stays on its tab.
            NotesEvent::Handover(..) | NotesEvent::SendMenu { .. } | NotesEvent::SelectTab(_) => {}
        }
    }

    fn notes_update(
        &mut self,
        update: watched_notes::Update,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let watched_notes::Update { frame, error, done } = update;
        // The page's own words can follow in later lines.
        let error = if done == Done::Group {
            error
        } else {
            error.and_then(|error| error.lines().next().map(str::to_owned))
        };
        if done == Done::Ended {
            self.notes_ended(error, window, cx);
            return;
        }
        let picking = self.annotating();
        if done == Done::Annotate {
            self.notes.arming = false;
        }
        let refused = error.is_some();
        let adding = self.notes.adding.take_if(|_| done == Done::Add);
        // The page left: the editor goes, but not its words.
        if !frame.notes().annotations.contains_key(&self.tab.0) {
            self.close_editor(window, cx);
            self.notes.lost.extend(adding.filter(|_| refused));
        } else if refused
            && self.notes.adding.is_none()
            && let Some(editor) = &mut self.notes.editor
        {
            editor.settle(false, cx);
        }
        // Drafts of an earlier watch, in its first frame, are not new.
        let before = &self.notes.frame;
        let drafts = |frame: &Frame| frame.notes().drafts_on(&self.tab);
        let connected = before.active().is_some();
        self.notes.shown |= connected && drafts(&frame) > drafts(before);
        let view = self.notes.view.clone();
        let (lost, gone, picked, back) = view.update(cx, |view, cx| {
            let (words, field) = (view.unsent(cx), view.edit_focus(cx));
            view.set_frame(&frame, cx);
            let kept = view.edit_focus(cx).is_some();
            let back = view.edit_button(cx);
            if done == Done::Edit {
                view.finish_edit(error.clone(), cx);
            } else if done == Done::Group {
                view.finish_group(error.clone(), cx);
            }
            let gone = field.filter(|_| view.edit_focus(cx).is_none());
            let picked = view.take_reply_focus(cx).is_some();
            (words.filter(|_| !kept), gone, picked, back)
        });
        self.notes.lost.extend(lost);
        self.notes.back_to_reply |= picked;
        if let Some(field) = gone {
            self.field_gone(&field);
            // Unless the person has gone on elsewhere. The button they pressed
            // can be another by now, which leaves the keys to the panel.
            let sent_from = self.notes.sent_from.take();
            let stayed = self.notes.focus[0].is_focused(window)
                || sent_from.is_some_and(|from| from.is_focused(window));
            if let Some(back) = back.filter(|_| stayed) {
                self.focus_field(back, window, cx);
            }
        }
        self.notes.frame = frame;
        if !matches!(done, Done::Edit | Done::Group) && refused {
            self.notes.error = error;
        }
        self.show_target(window, cx);
        if picking && !self.annotating() {
            self.focus_reply(window, cx);
        }
        self.clear_unsent_notice(cx);
        cx.notify();
    }

    /// The worker is gone, and answers nothing more. The last notes stay, and
    /// with them what the person writes.
    fn notes_ended(&mut self, error: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        self.stop_notes(window, cx);
        let notes = &mut self.notes;
        notes.lost.extend(notes.adding.take());
        let failed = error.clone();
        let failed = failed.unwrap_or_else(|| "The notes were disconnected.".into());
        notes.view.update(cx, |view, cx| {
            view.set_frame(&notes.frame, cx);
            view.release_edit(failed, cx);
            view.end_group_request(cx);
        });
        if error.is_some() {
            notes.error = error;
        }
        self.clear_unsent_notice(cx);
        cx.notify();
    }

    /// Takes the editor away and keeps the words that are not in a note yet.
    fn close_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = self.notes.editor.take() else {
            return;
        };
        self.notes.lost.extend(editor.unfinished(cx));
        match &self.notes.viewer {
            Some(_) => self.field_gone(&editor.input.focus_handle(cx)),
            None if self.notes.focus[0].contains_focused(window, cx) => {}
            None => self.focus.focus(window, cx),
        }
    }

    /// Opens the editor for the picked element, or moves it there.
    fn show_target(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let notes = self.notes.frame.notes();
        let Some(annotation) = notes.annotations.get(&self.tab.0) else {
            return;
        };
        let (picks, moves) = (annotation.picks, annotation.moves());
        let partly_added = annotation.partly_added();
        let target = notes.target(&self.tab).cloned();
        // The worker still answers what it had when the watch ended.
        if self.ended.is_some() || target.is_none() && self.notes.editor.is_none() {
            return;
        }
        let editor = self.notes.editor.get_or_insert_with(|| Editor {
            input: cx.new(|cx| TextareaState::new(window, cx).placeholder("Write a note…")),
            target: None,
            picks: 0,
            boundaries: Vec::new(),
            settled: false,
            partly_added: false,
        });
        if editor.partly_added != partly_added {
            editor.partly_added = partly_added;
            editor.settle(editor.settled, cx);
        }
        let changed = editor.target != target || editor.boundaries.len() != moves;
        if changed {
            let text = editor.input.read(cx).value();
            editor.boundaries.resize(moves, text);
            editor.target = target;
        }
        if changed || editor.picks != picks {
            editor.picks = picks;
            editor.input.update(cx, |input, cx| {
                // It also ends the undo group: what is typed next is undone
                // on its own.
                let end = input.value().len();
                input.set_selected_range(end..end, cx);
            });
            let field = editor.input.focus_handle(cx);
            self.focus_field(field, window, cx);
        }
    }

    /// Adding and going back need the page, which waits for its dialog.
    fn can_change_note(&self) -> bool {
        let editor = self.notes.editor.as_ref();
        self.control.dialog.is_none() && editor.is_some_and(|editor| !editor.settled)
    }

    fn undo_move(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.can_change_note() {
            self.act_on_notes(NotesAction::UndoMove(self.tab.clone()), window, cx);
        }
    }

    fn add_note(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let editor = self.notes.editor.as_ref();
        if self.can_change_note()
            && let Some(editor) = editor.filter(|editor| editor.target.is_some())
            && let Some(text) = editor.unfinished(cx)
        {
            let (tab, text) = (self.tab.clone(), text.trim().to_owned());
            self.act_on_notes(NotesAction::Queue { tab, text }, window, cx);
        }
    }

    pub(super) fn annotate_button(&self, cx: &mut Context<Self>) -> Button {
        let picking = self.picker().is_some();
        let blocked = self.annotate_blocked(cx).filter(|_| !picking);
        let (label, tooltip) = match blocked {
            _ if picking => ("Cancel pick", "Cancel pick (Escape)"),
            Some(why) => ("Annotate", why),
            None => ("Annotate", "Pick an element and write a note on it"),
        };
        // By what it does and in which tab, as the button for control.
        let id = if picking { "cancel-pick" } else { "annotate" };
        Button::new(self.id_here(id, cx.entity_id()))
            .debug_selector(|| "annotate".into())
            .ghost()
            .small()
            .icon(IconName::SquareMousePointer)
            .selected(picking)
            .accessibility_label(label)
            .tooltip(tooltip)
            .disabled(
                blocked.is_some()
                    || self.notes.arming && !picking
                    || self.picker() == Some(&PickerState::Cancelling),
            )
            .on_click(cx.listener(|view, _, window, cx| match view.picker() {
                None => view.start_pick(NotesAction::Annotate(view.tab.clone()), window, cx),
                Some(_) => view.cancel_pick(window, cx),
            }))
    }

    pub(super) fn notes_button(&self, cx: &mut Context<Self>) -> Button {
        let label = if self.notes.shown {
            "Hide notes"
        } else {
            "Show notes"
        };
        Button::new(self.id_here("toggle-notes", cx.entity_id()))
            .debug_selector(|| "toggle-notes".into())
            .ghost()
            .small()
            .icon(IconName::StickyNote)
            .selected(self.notes.shown)
            .accessibility_label(label)
            .tooltip(label)
            .on_click(cx.listener(|view, _, window, cx| {
                view.notes.shown = !view.notes.shown;
                if view.notes.shown {
                    view.start_notes(window, cx);
                } else {
                    view.focus.focus(window, cx);
                }
                cx.notify();
            }))
    }

    /// `page` with the notes: the panel beside it or in its place, and the
    /// editor beside the picked element or, without room there, above the
    /// page.
    pub(super) fn with_notes(
        &self,
        page: gpui::Stateful<gpui::Div>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let covers = self.notes_cover_page(window);
        let panel = self.panel_is_drawn(window).then(|| {
            let facts = NotesFacts {
                shown: Some(self.tab.clone()),
                can_act: self.ended.is_none(),
                repick_blocked: self.annotate_blocked(cx),
                agent: true,
                joined: true,
                stays_on_tab: true,
                scroll: Some(self.notes.scroll.clone()),
                fills: true,
                ..NotesFacts::default()
            };
            let pick_starts = self.notes.arming;
            self.notes.view.update(cx, |view, _| {
                view.set_facts(facts);
                view.pick_starts = pick_starts;
            });
            div()
                .debug_selector(|| "notes".into())
                .track_focus(&self.notes.focus[0])
                .capture_action(cx.listener(|view, _: &Escape, window, cx| {
                    view.escape_in_panel(window, cx);
                }))
                .on_key_down(cx.listener(|view, event: &gpui::KeyDownEvent, window, cx| {
                    // One of its buttons has the keys.
                    if event.keystroke.key == "escape" {
                        view.escape_in_panel(window, cx);
                    }
                }))
                .flex_none()
                .h_full()
                .map(|panel| match covers {
                    true => panel.w_full(),
                    false => panel.w(theme::ui(PANEL).min(self.room(window).width * 0.42)),
                })
                .child(self.notes.view.clone())
        });
        let mut card = self.files_card(cx).filter(|_| !self.is_low(window));
        let view = cx.entity();
        let place = self.editor_place();
        let editor = self.note_editor(place, cx);
        let (docked, floating) = match place {
            Place::Beside(_) => (None, editor),
            Place::Above | Place::Right => (editor, None),
        };
        div()
            .relative()
            .flex_1()
            .min_h_0()
            .flex()
            .children((!covers).then(|| {
                div()
                    .relative()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .flex()
                    .map(|room| match place {
                        Place::Right => room.flex_row_reverse(),
                        _ => room.flex_col(),
                    })
                    .child(
                        canvas(
                            move |bounds, window, cx| {
                                if view.read(cx).notes.room != bounds.size {
                                    // The editor is placed for this room.
                                    window.defer(cx, move |_, cx| {
                                        view.update(cx, |view, cx| {
                                            view.notes.room = bounds.size;
                                            cx.notify();
                                        });
                                    });
                                }
                            },
                            |_, (), _, _| {},
                        )
                        .absolute()
                        .inset_0(),
                    )
                    .children(docked)
                    .child(page.children(floating).children(card.take()))
            }))
            .children(panel)
            // A question waits for two minutes only, so the notes hide none.
            .children(card)
    }

    pub(super) fn is_low(&self, window: &Window) -> bool {
        self.room(window).height < theme::ui(LOW_BELOW)
    }

    fn is_narrow(&self, window: &Window) -> bool {
        self.room(window).width < theme::ui(NARROW_BELOW)
    }

    fn editor_place(&self) -> Place {
        let above = theme::ui(EDITOR[1] + PAGE) + px(MARGIN * 2.);
        match self.beside_element() {
            Some(at) => Place::Beside(at),
            None if self.notes.room.height < above => Place::Right,
            None => Place::Above,
        }
    }

    /// Where the editor goes beside its element, from the page area's top
    /// left corner. `None` where no side has the room, where it could cover a
    /// dialog, or while nobody knows where the element is: the page does not
    /// say where a scroll moved it.
    fn beside_element(&self) -> Option<[f32; 2]> {
        let target = self.notes.editor.as_ref()?.target.as_ref()?;
        if self.notes.frame.notes().target_moved(&self.tab) || self.control.dialog.is_some() {
            return None;
        }
        let Bounds {
            x,
            y,
            width,
            height,
        } = target.bounds;
        let room = [self.notes.room.width, self.notes.room.height].map(f64::from);
        let element = view_rect([x, y, width, height], room, self.frame.as_ref()?.css)?;
        let editor = EDITOR.map(|side| f32::from(theme::ui(side)));
        beside(
            element.map(|side| side as f32),
            editor,
            room.map(|side| side as f32),
            target.in_row,
        )
    }

    fn note_editor(
        &self,
        place: Place,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement + use<>> {
        let editor = self.notes.editor.as_ref()?;
        let theme = cx.theme();
        let tight = place == Place::Right;
        let (mut room, mut margin) = (self.notes.room, MARGIN);
        if tight {
            room.width *= RIGHT_SHARE;
            margin /= 2.;
        }
        let room = room - size(px(margin * 2.), px(margin * 2.));
        let picked = editor.target.is_some();
        let empty = editor.unfinished(cx).is_none();
        let can_change = self.can_change_note();
        let can_undo = can_change && !editor.boundaries.is_empty();
        let selected = self
            .notes
            .frame
            .notes()
            .annotations
            .get(&self.tab.0)
            .map_or(0, |a| a.selected());
        let button = |id: &'static str, label: &'static str| {
            let button = Button::new(id).debug_selector(|| id.into()).label(label);
            match tight {
                true => button.xsmall(),
                false => button.small(),
            }
        };
        let card = div()
            .id("note-editor")
            .debug_selector(|| "note-editor".into())
            .track_focus(&self.notes.focus[1])
            .w(theme::ui(EDITOR[0]).min(room.width))
            .h(theme::ui(EDITOR[1]).min(room.height))
            .map(|card| match place {
                Place::Beside([x, y]) => card.absolute().left(px(x)).top(px(y)),
                Place::Above => card.flex_none().m(px(MARGIN)).self_end(),
                Place::Right => card.flex_none().m(px(margin)),
            })
            .overflow_y_scroll()
            .occlude()
            .cursor_default()
            .flex()
            .flex_col()
            .gap(theme::ui(if tight { 3. } else { 6. }))
            .p(theme::ui(margin))
            .bg(theme::SURFACE_2)
            .text_color(theme.foreground)
            .border_1()
            .border_color(theme::LINE_STRONG)
            .rounded(theme::RADIUS_MD)
            .shadow_md()
            .capture_action(cx.listener(|view, _: &Escape, window, cx| {
                cx.stop_propagation();
                view.cancel_pick(window, cx);
            }))
            .capture_action(cx.listener(|view, enter: &Enter, window, cx| {
                if view.notes.picker_enter_held {
                    cx.stop_propagation();
                } else if enter.secondary {
                    cx.stop_propagation();
                    view.add_note(window, cx);
                }
            }))
            .capture_action(cx.listener(|view, _: &Undo, window, cx| {
                let editor = view.notes.editor.as_ref();
                // The words go back first, then the move.
                if editor.is_some_and(|editor| {
                    editor.boundaries.last() == Some(&editor.input.read(cx).value())
                }) {
                    cx.stop_propagation();
                    view.undo_move(window, cx);
                }
            }))
            .on_key_down(cx.listener(|view, event: &gpui::KeyDownEvent, window, cx| {
                // One of its buttons has the keys.
                if event.keystroke.key == "escape" {
                    cx.stop_propagation();
                    view.cancel_pick(window, cx);
                }
            }))
            .child(
                div()
                    .debug_selector(|| "note-editor-header".into())
                    .flex_none()
                    .h(theme::ui(HEADER_LINE))
                    .line_height(theme::ui(HEADER_LINE))
                    .text_sm()
                    .child(composer_header(selected)),
            )
            .child(
                leaves_on_tab(div())
                    .debug_selector(|| "note-editor-field".into())
                    .flex_1()
                    .min_h(theme::ui(20.))
                    .child(
                        Textarea::new(&editor.input)
                            .aria_label("Note text")
                            .readonly(editor.settled || editor.partly_added)
                            .h(relative(1.))
                            .w_full(),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_none()
                    .when(!tight, |row| row.gap_2())
                    // Without the room, only when it can be used.
                    .children((!tight || can_undo).then(|| {
                        button("undo-move", if picked { "Undo" } else { "Pick again" })
                            .ghost()
                            .disabled(!can_undo)
                            .on_click(cx.listener(|view, _, window, cx| view.undo_move(window, cx)))
                    }))
                    .child(div().flex_1())
                    .child(
                        button("cancel-note", "Cancel").ghost().on_click(
                            cx.listener(|view, _, window, cx| view.cancel_pick(window, cx)),
                        ),
                    )
                    .child(
                        button("add-note", "Add")
                            .primary()
                            .disabled(!can_change || !picked || empty)
                            .on_click(cx.listener(|view, _, window, cx| view.add_note(window, cx))),
                    ),
            );
        Some(card)
    }

    /// The words of notes that were not added.
    pub(super) fn lost_notes(&self, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        if self.notes.lost.is_empty() {
            return None;
        }
        let rows = (self.notes.lost.iter().enumerate()).map(|(at, words)| {
            let copied = words.to_string();
            div()
                .flex()
                .items_start()
                .gap_1()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(format!("Your note was not added: {words}")),
                )
                .child(
                    Button::new(("copy-lost-note", at))
                        .xsmall()
                        .outline()
                        .label("Copy")
                        .on_click(move |_, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(copied.clone()));
                        }),
                )
                .child(
                    Button::new(("dismiss-lost-note", at))
                        .debug_selector(|| "dismiss-lost-note".into())
                        .xsmall()
                        .ghost()
                        .label("Dismiss")
                        .on_click(cx.listener(move |view, _, _, cx| {
                            view.notes.lost.remove(at);
                            view.clear_unsent_notice(cx);
                            cx.notify();
                        })),
                )
        });
        let rows = rows.collect::<Vec<_>>();
        Some(
            div()
                .id("lost-notes")
                .flex_none()
                .max_h(theme::ui(60.))
                .overflow_y_scroll()
                .px_3()
                .py_2()
                .flex()
                .flex_col()
                .gap_2()
                .text_sm()
                .children(rows),
        )
    }

    fn open_viewer(&mut self, capture: &OpenCapture, window: &mut Window, cx: &mut Context<Self>) {
        let captures = Captures::new(capture.images.clone(), capture.comparison);
        if self.notes.viewer.is_some() || !captures.has(capture.after) {
            return;
        }
        let (title, after) = (capture.text.clone(), capture.after);
        // As in Settings, the window does not know the system's choice yet.
        let reduce_motion = false;
        let view =
            cx.new(|cx| CaptureViewer::new(title, captures, after, reduce_motion, px(0.), cx));
        view.focus_handle(cx).focus(window, cx);
        let closed = cx.subscribe_in(&view, window, |view, _, _: &ViewerClosed, window, cx| {
            view.close_viewer(window, cx);
        });
        self.notes.viewer = Some(Viewer {
            view,
            origin: capture.focus.clone(),
            _closed: closed,
        });
        cx.notify();
    }

    pub(super) fn close_viewer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(Viewer { view, origin, .. }) = self.notes.viewer.take() {
            view.update(cx, |view, cx| view.release(window, cx));
            // It can have gone in the meantime, as a note's thumbnails do.
            match self.focus.contains(&origin, window) {
                true => origin.focus(window, cx),
                false => self.focus.focus(window, cx),
            }
            cx.notify();
        }
    }

    /// For the frame, whose whole room it takes.
    pub(super) fn capture_viewer(&self) -> Option<AnyElement> {
        let viewer = self.notes.viewer.as_ref()?;
        Some(viewer.view.clone().into_any_element())
    }
}

/// Where an editor of `size` has room beside the element at `[x, y, width,
/// height]` of an area. Prefer above or below a row to leave its neighbours clear.
fn beside(
    [x, y, width, height]: [f32; 4],
    size: [f32; 2],
    area: [f32; 2],
    in_row: bool,
) -> Option<[f32; 2]> {
    let [right, bottom] = [0, 1].map(|axis| area[axis] - size[axis] - MARGIN);
    if right < MARGIN || bottom < MARGIN {
        return None;
    }
    let along = [x.clamp(MARGIN, right), y.clamp(MARGIN, bottom)];
    let mut positions = [
        [x + width + GAP, along[1]],
        [x - size[0] - GAP, along[1]],
        [along[0], y + height + GAP],
        [along[0], y - size[1] - GAP],
    ];
    if in_row {
        positions.rotate_left(2);
    }
    positions
        .into_iter()
        .find(|[x, y]| (MARGIN..=right).contains(x) && (MARGIN..=bottom).contains(y))
}

#[cfg(test)]
mod tests {
    use clast_browser_sdk::{Note, NoteStatus, Tab, Untrusted};
    use gpui::{Modifiers, MouseButton, Point, TestAppContext, VisualTestContext, point};

    use super::super::leave::Target;
    use super::super::tests::{
        asked, beside as beside_it, empty_page, frame as window_frame, watching,
    };
    use super::super::{Command as PageCommand, Frame as Shot};
    use super::*;
    use crate::NotesFrame;
    use crate::ui::press_keys;
    use crate::ui::sidebar::PageSidebar;

    struct Sent {
        notes: mpsc::UnboundedReceiver<Command>,
        page: mpsc::UnboundedReceiver<PageCommand>,
    }

    impl Sent {
        fn act(&mut self) -> Option<NotesAction> {
            match self.notes.try_recv().ok()? {
                Command::Act(action) => Some(action),
                Command::Input(input) => panic!("the pointer moved: {input:?}"),
            }
        }
    }

    /// A Chromium tab of 800 by 400 in a window of `width` by `height`, and
    /// what the window sends to the notes and to the page.
    fn noted(
        width: f32,
        height: f32,
        percent: u32,
        cx: &mut TestAppContext,
    ) -> (Entity<WatchWindow>, Sent, &mut VisualTestContext) {
        let image = empty_page(cx);
        let (view, cx) = watching(cx);
        cx.update(|_, cx| theme::set_interface_size(percent, cx));
        cx.simulate_resize(size(px(width), px(height)));
        let (notes, notes_sent) = mpsc::unbounded_channel();
        let (page, page_sent) = mpsc::unbounded_channel();
        view.update(cx, |view, cx| {
            view.chromium = true;
            view.frame = Some(Shot {
                image,
                css: [800., 400.],
                revision: 1,
                url: "http://a.test/".into(),
            });
            view.notes.commands = Some(notes);
            view.send = page;
            cx.notify();
        });
        cx.run_until_parked();
        let sent = Sent {
            notes: notes_sent,
            page: page_sent,
        };
        (view, sent, cx)
    }

    fn blank() -> Frame {
        let mut frame = Frame::default();
        frame.opened(Tab("t1".into()));
        frame
    }

    fn pick(frame: &mut Frame, x: f64) {
        let bounds = Bounds {
            x,
            y: 20.,
            width: 80.,
            height: 30.,
        };
        frame.notes.pick_for_test(&Tab("t1".into()), bounds, false);
    }

    fn update(
        view: &Entity<WatchWindow>,
        frame: &Frame,
        error: Option<&str>,
        done: Done,
        cx: &mut VisualTestContext,
    ) {
        let update = watched_notes::Update {
            frame: frame.clone(),
            error: error.map(str::to_owned),
            done,
        };
        view.update_in(cx, |view, window, cx| view.notes_update(update, window, cx));
        cx.run_until_parked();
    }

    fn answered(png: bool) -> Frame {
        let mut frame = blank();
        let note = Note {
            note: "n1".into(),
            tab: "t1".into(),
            url: "http://a.test/".into(),
            revision: 1,
            r#ref: "e1".into(),
            element: Untrusted {
                origin: "http://a.test".into(),
                nonce: "0".into(),
                text: "button".into(),
            },
            text: "Make it green".into(),
            request_revision: Some(1),
            round: Some(1),
            history: Vec::new(),
            linked_to: None,
            group: None,
            pick: None,
            legacy_locked: false,
            unreached: false,
            status: NoteStatus::Answered,
            screenshot: png,
            answer: None,
        };
        let pin = png.then(|| {
            let mut png = Vec::new();
            let mut header = png::Encoder::new(&mut png, 2, 1).write_header().unwrap();
            header.write_image_data(&[0, 255]).unwrap();
            header.finish().unwrap();
            ("n1".into(), png)
        });
        frame.notes = NotesFrame::for_panel_test(vec![note], pin);
        frame.notes.answer_for_test();
        frame
    }

    fn click(cx: &mut VisualTestContext, selector: &'static str) {
        let at = cx.debug_bounds(selector).expect(selector).center();
        cx.simulate_click(at, Modifiers::none());
        cx.run_until_parked();
    }

    /// Gives the person control of the page.
    fn drive(view: &Entity<WatchWindow>, cx: &mut VisualTestContext) {
        view.update_in(cx, |view, window, cx| {
            let mut control = super::super::Control::default();
            control.driving = true;
            view.update_control(control, window);
            cx.notify();
        });
        cx.run_until_parked();
    }

    fn words(view: &Entity<WatchWindow>, cx: &VisualTestContext) -> String {
        view.read_with(cx, |view, cx| {
            let editor = view.notes.editor.as_ref().unwrap();
            editor.input.read(cx).value().into()
        })
    }

    fn go_to(target: Target, cx: &mut VisualTestContext) {
        let browser = window_frame(cx);
        browser.update_in(cx, |browser, window, cx| browser.go_to(target, window, cx));
    }

    /// Leaves for the start page; true when that dropped the tab's view.
    fn leaves(view: &Entity<WatchWindow>, cx: &mut VisualTestContext) -> bool {
        go_to(Target::Home, cx);
        view.read_with(cx, |view, _| view.frame.is_none())
    }

    #[test]
    fn the_editor_takes_the_first_side_of_its_element_with_room() {
        let area = [800., 600.];
        let at = |element| beside(element, EDITOR, area, false).unwrap();
        assert_eq!(at([10., 20., 80., 30.]), [100., 20.]);
        assert_eq!(at([700., 590., 80., 30.]), [410., 454.]);
        assert_eq!(at([0., 20., 800., 30.]), [8., 60.]);
        assert_eq!(at([0., 500., 800., 30.]), [8., 352.]);
        assert_eq!(beside([0., 0., 800., 600.], EDITOR, area, false), None);
        assert_eq!(
            beside([10., 20., 80., 30.], EDITOR, [270., 600.], false),
            None
        );
    }

    #[test]
    fn the_editor_leaves_the_row_free_when_it_can() {
        let row = [100., 200., 80., 30.];
        assert_eq!(beside(row, EDITOR, [800., 600.], true), Some([100., 240.]));
        assert_eq!(beside(row, EDITOR, [800., 300.], true), Some([100., 52.]));
        assert_eq!(beside(row, EDITOR, [800., 600.], false), Some([190., 200.]));
    }

    #[gpui::test]
    fn selection_header_leaves_room_for_the_note_field(cx: &mut TestAppContext) {
        let (view, _, cx) = noted(960., 650., 100, cx);
        let mut frame = blank();
        pick(&mut frame, 100.);
        update(&view, &frame, None, Done::Annotate, cx);
        assert_eq!(composer_header(1), "Shift-click adds more");
        let header = cx.debug_bounds("note-editor-header").unwrap();
        let field = cx.debug_bounds("note-editor-field").unwrap();
        assert!(!header.is_empty());
        assert!(!header.intersects(&field));
        assert!(field.size.height >= px(40.));
        for x in [220., 340.] {
            frame.notes.pick_for_test(
                &Tab("t1".into()),
                Bounds {
                    x,
                    y: 20.,
                    width: 80.,
                    height: 30.,
                },
                true,
            );
        }
        update(&view, &frame, None, Done::Other, cx);
        assert_eq!(composer_header(3), "3 elements");
        let header = cx.debug_bounds("note-editor-header").unwrap();
        let grouped = cx.debug_bounds("note-editor-field").unwrap();
        assert!(!header.intersects(&grouped));
        assert_eq!(grouped.size.height, field.size.height);
    }

    #[gpui::test]
    fn a_pick_gets_the_pointer_and_the_page_none_of_it(cx: &mut TestAppContext) {
        let (view, mut sent, cx) = noted(960., 650., 100, cx);
        click(cx, "annotate");
        assert!(matches!(sent.act(), Some(NotesAction::Annotate(_))));
        let at = view.read_with(cx, |view, _| view.page_bounds.get().center());
        cx.simulate_mouse_move(at, None, Modifiers::none());
        cx.simulate_mouse_down(at, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_up(at, MouseButton::Left, Modifiers::none());
        assert!(matches!(
            sent.notes.try_recv(),
            Ok(Command::Input(DriveInput::Move { .. }))
        ));
        assert!(matches!(
            sent.notes.try_recv(),
            Ok(Command::Input(DriveInput::Click { count: 1, .. }))
        ));
        cx.simulate_keystrokes("a escape");
        assert!(matches!(sent.act(), Some(NotesAction::Discard(_))));
        assert!(sent.page.try_recv().is_err(), "the page got input");
    }

    #[gpui::test]
    fn another_pick_keeps_the_words_and_undo_takes_them_back_first(cx: &mut TestAppContext) {
        let (view, mut sent, cx) = noted(960., 650., 100, cx);
        let mut frame = blank();
        pick(&mut frame, 100.);
        update(&view, &frame, None, Done::Annotate, cx);
        cx.simulate_input("One");
        pick(&mut frame, 400.);
        update(&view, &frame, None, Done::Other, cx);
        cx.simulate_input(" two");
        assert_eq!(words(&view, cx), "One two");
        cx.simulate_keystrokes("ctrl-z");
        assert_eq!(words(&view, cx), "One");
        assert!(sent.act().is_none(), "only words so far");
        cx.simulate_keystrokes("ctrl-z");
        assert!(matches!(sent.act(), Some(NotesAction::UndoMove(_))));
        cx.simulate_keystrokes("ctrl-enter");
        assert!(matches!(
            sent.act(),
            Some(NotesAction::Queue { text, .. }) if text == "One"
        ));
    }

    #[gpui::test]
    fn picker_shortcut_returns_the_keys_and_a_held_enter_stays_with_its_pick(
        cx: &mut TestAppContext,
    ) {
        let (view, mut sent, cx) = noted(960., 650., 100, cx);
        let mut frame = blank();
        pick(&mut frame, 100.);
        update(&view, &frame, None, Done::Annotate, cx);
        cx.simulate_input("One");
        let editor_has_keys = |cx: &mut VisualTestContext| {
            view.update_in(cx, |view, window, cx| {
                view.notes.focus[1].contains_focused(window, cx)
            })
        };
        cx.simulate_keystrokes("ctrl-alt-p");
        assert!(!editor_has_keys(cx));
        cx.simulate_keystrokes("ctrl-alt-p");
        assert!(editor_has_keys(cx));

        cx.simulate_keystrokes("ctrl-alt-p");
        let enter = |is_held| gpui::KeyDownEvent {
            keystroke: gpui::Keystroke::parse("shift-enter").unwrap(),
            is_held,
            prefer_character_input: false,
        };
        cx.simulate_event(enter(false));
        assert!(matches!(
            sent.notes.try_recv(),
            Ok(Command::Input(DriveInput::Key { key })) if key == "Shift+Enter"
        ));
        cx.simulate_event(enter(true));
        assert!(sent.notes.try_recv().is_err());
        pick(&mut frame, 400.);
        update(&view, &frame, None, Done::Other, cx);
        assert!(editor_has_keys(cx));
        cx.simulate_event(enter(true));
        assert_eq!(words(&view, cx), "One");

        cx.simulate_event(gpui::KeyUpEvent {
            keystroke: enter(false).keystroke,
        });
        cx.simulate_keystrokes("shift-enter");
        assert_eq!(words(&view, cx), "One\n");
    }

    #[gpui::test]
    fn leaving_the_tab_waits_for_the_words_of_a_note(cx: &mut TestAppContext) {
        let (view, mut sent, cx) = noted(960., 650., 100, cx);
        let mut frame = blank();
        pick(&mut frame, 100.);
        update(&view, &frame, None, Done::Annotate, cx);
        cx.simulate_input("Make it green");
        assert!(!leaves(&view, cx));
        let other = view.update(cx, |view, _| {
            assert_eq!(view.stay_notice.take(), Some(UNSENT));
            beside_it(view, "t2")
        });
        go_to(other, cx);
        view.update_in(cx, |view, window, cx| {
            assert_eq!(view.stay_notice, Some(UNSENT));
            assert_eq!(view.tab.0, "t1");
            assert!(view.notes.has_keys(window, cx), "the words lost the keys");
        });
        // Refused by the service, the words stay in the editor.
        click(cx, "add-note");
        assert!(matches!(sent.act(), Some(NotesAction::Queue { .. })));
        assert!(!leaves(&view, cx), "nobody knows yet that it was added");
        update(&view, &frame, Some("The page changed."), Done::Add, cx);
        assert_eq!(words(&view, cx), "Make it green");
        assert!(!leaves(&view, cx));
        click(cx, "cancel-note");
        assert!(matches!(sent.act(), Some(NotesAction::Discard(_))));
        view.read_with(cx, |view, _| assert_eq!(view.stay_notice, None));
        assert!(leaves(&view, cx));
    }

    #[gpui::test]
    fn words_outlive_the_page_and_the_watch_until_dismissed(cx: &mut TestAppContext) {
        for ends in [false, true] {
            let (view, _sent, cx) = noted(960., 650., 100, cx);
            let mut frame = blank();
            pick(&mut frame, 100.);
            update(&view, &frame, None, Done::Annotate, cx);
            cx.simulate_input("Make it green");
            if ends {
                view.update_in(cx, |view, window, cx| {
                    view.end("The tab was closed.".into(), window, cx)
                });
                // The worker answers once more before it ends.
                update(&view, &frame, None, Done::Other, cx);
                view.read_with(cx, |view, _| assert!(view.notes.editor.is_none()));
            } else {
                update(&view, &blank(), None, Done::Other, cx);
            }
            cx.run_until_parked();
            view.read_with(cx, |view, _| assert_eq!(view.notes.lost, ["Make it green"]));
            assert!(!leaves(&view, cx));
            click(cx, "dismiss-lost-note");
            assert!(leaves(&view, cx));
        }
    }

    #[gpui::test]
    fn a_reply_outlives_its_connection_and_a_try_to_leave(cx: &mut TestAppContext) {
        let (view, mut sent, cx) = noted(960., 650., 100, cx);
        click(cx, "toggle-notes");
        update(&view, &answered(false), None, Done::Other, cx);
        click(cx, "note-reply-n1");
        assert!(leaves_untouched(&view, cx), "nothing is written yet");
        cx.simulate_input("Darker");
        assert!(!leaves(&view, cx));
        click(cx, "note-reply-send");
        assert!(matches!(sent.act(), Some(NotesAction::Reply { text, .. }) if text == "Darker"));
        update(&view, &Frame::default(), Some("Lost."), Done::Ended, cx);
        let unsent = view.read_with(cx, |view, cx| view.notes.view.read(cx).unsent(cx));
        assert_eq!(unsent.as_deref(), Some("Darker"));
        assert!(!leaves(&view, cx));
        // A list without the note leaves only the words.
        update(&view, &blank(), None, Done::Other, cx);
        view.read_with(cx, |view, _| assert_eq!(view.notes.lost, ["Darker"]));
    }

    #[gpui::test]
    fn a_reply_stays_in_view_when_the_only_tab_closes(cx: &mut TestAppContext) {
        let (view, _sent, cx) = noted(960., 650., 100, cx);
        click(cx, "toggle-notes");
        update(&view, &answered(false), None, Done::Other, cx);
        click(cx, "note-reply-n1");
        cx.simulate_input("Dark");
        let mut left = answered(false);
        left.tabs = Frame::default().tabs;
        update(&view, &left, None, Done::Other, cx);
        view.update_in(cx, |view, window, cx| {
            view.end("The tab was closed.".into(), window, cx);
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("note-field").is_some());
        cx.simulate_input("er");
        let unsent = view.read_with(cx, |view, cx| view.notes.view.read(cx).unsent(cx));
        assert_eq!(unsent.as_deref(), Some("Darker"));
        // The person folds the group with the field.
        click(cx, "notes-other-tabs");
        assert!(cx.debug_bounds("note-field").is_none());
        assert!(!leaves(&view, cx));
        cx.run_until_parked();
        assert!(
            cx.debug_bounds("note-field").is_some(),
            "nothing says what to finish"
        );
        cx.simulate_input("!");
        let unsent = view.read_with(cx, |view, cx| view.notes.view.read(cx).unsent(cx));
        assert_eq!(unsent.as_deref(), Some("Darker!"));
    }

    fn leaves_untouched(view: &Entity<WatchWindow>, cx: &VisualTestContext) -> bool {
        view.read_with(cx, |view, cx| view.notes.unsent(cx).is_none())
    }

    #[gpui::test]
    fn an_open_capture_takes_the_keys_and_gives_the_focus_back(cx: &mut TestAppContext) {
        let (view, mut sent, cx) = noted(960., 650., 100, cx);
        click(cx, "toggle-notes");
        update(&view, &answered(true), None, Done::Other, cx);
        drive(&view, cx);
        click(cx, "note-before-n1");
        while sent.page.try_recv().is_ok() {}
        let origin = view.read_with(cx, |view, _| {
            view.notes.viewer.as_ref().unwrap().origin.clone()
        });
        cx.simulate_click(point(px(200.), px(400.)), Modifiers::none());
        cx.simulate_keystrokes("a tab ctrl-r escape");
        cx.run_until_parked();
        assert!(sent.page.try_recv().is_err(), "the page got input");
        view.read_with(cx, |view, _| assert!(view.notes.viewer.is_none()));
        cx.update(|window, _| assert!(origin.is_focused(window)));
    }

    fn viewer_has_keys(view: &Entity<WatchWindow>, cx: &mut VisualTestContext) -> bool {
        view.update_in(cx, |view, window, cx| {
            let viewer = view.notes.viewer.as_ref().unwrap();
            viewer.view.focus_handle(cx).is_focused(window)
        })
    }

    #[gpui::test]
    fn nothing_takes_the_keys_from_an_open_capture(cx: &mut TestAppContext) {
        let (view, _sent, cx) = noted(960., 650., 100, cx);
        click(cx, "toggle-notes");
        let mut frame = answered(true);
        update(&view, &frame, None, Done::Other, cx);
        click(cx, "note-reply-n1");
        cx.simulate_input("Darker");
        click(cx, "note-before-n1");
        assert!(!leaves(&view, cx), "the reply is not sent");
        assert!(viewer_has_keys(&view, cx), "a try to leave took the keys");
        cx.simulate_keystrokes("x escape y");
        let unsent = view.read_with(cx, |view, cx| view.notes.view.read(cx).unsent(cx));
        assert_eq!(unsent.as_deref(), Some("Darkery"), "it goes on there");

        click(cx, "note-before-n1");
        pick(&mut frame, 100.);
        update(&view, &frame, None, Done::Annotate, cx);
        assert!(viewer_has_keys(&view, cx), "a pick took the keys");
        cx.simulate_keystrokes("x escape");
        cx.simulate_input("Note");
        assert_eq!(words(&view, cx), "Note");

        // The editor goes with its page, below an open capture.
        click(cx, "note-before-n1");
        view.update(cx, |view, cx| {
            let editor = view.notes.editor.as_ref().unwrap();
            view.notes.viewer.as_mut().unwrap().origin = editor.input.focus_handle(cx);
        });
        update(&view, &answered(true), None, Done::Other, cx);
        assert!(viewer_has_keys(&view, cx), "the editor's end took the keys");
        cx.simulate_keystrokes("escape");
        view.update_in(cx, |view, window, _| assert!(view.focus.is_focused(window)));
    }

    #[gpui::test]
    fn a_closed_capture_gives_no_keys_to_a_reply_that_is_gone(cx: &mut TestAppContext) {
        let (view, _sent, cx) = noted(960., 650., 100, cx);
        click(cx, "toggle-notes");
        let frame = answered(true);
        update(&view, &frame, None, Done::Other, cx);
        click(cx, "note-reply-n1");
        cx.simulate_input("Darker");
        click(cx, "note-reply-send");
        click(cx, "note-before-n1");
        assert!(!leaves(&view, cx), "nobody knows yet that it was sent");
        update(&view, &frame, None, Done::Edit, cx);
        assert!(viewer_has_keys(&view, cx));
        cx.simulate_keystrokes("escape");
        view.update_in(cx, |view, window, _| assert!(view.focus.is_focused(window)));
    }

    #[gpui::test]
    fn a_reply_that_goes_as_its_capture_closes_leaves_the_window_the_keys(cx: &mut TestAppContext) {
        let (view, _sent, cx) = noted(960., 650., 100, cx);
        click(cx, "toggle-notes");
        let frame = answered(true);
        update(&view, &frame, None, Done::Other, cx);
        click(cx, "note-reply-n1");
        cx.simulate_input("Darker");
        click(cx, "note-reply-send");
        click(cx, "note-before-n1");
        assert!(!leaves(&view, cx), "nobody knows yet that it was sent");
        // Nothing is drawn between the answer and Close.
        view.update_in(cx, |view, window, cx| {
            let sent = watched_notes::Update {
                frame,
                error: None,
                done: Done::Edit,
            };
            view.notes_update(sent, window, cx);
            view.close_viewer(window, cx);
        });
        cx.run_until_parked();
        view.update_in(cx, |view, window, _| assert!(view.focus.is_focused(window)));
    }

    /// A reply with words, and a pick for it that has not started yet.
    fn picking_for_a_reply(
        width: f32,
        height: f32,
        cx: &mut TestAppContext,
    ) -> (Entity<WatchWindow>, Sent, &mut VisualTestContext) {
        let (view, mut sent, cx) = noted(width, height, 100, cx);
        click(cx, "toggle-notes");
        update(&view, &answered(false), None, Done::Other, cx);
        click(cx, "note-reply-n1");
        cx.simulate_input("Dark");
        view.update(cx, |view, cx| {
            view.notes.view.update(cx, |notes, cx| notes.pick_again(cx));
        });
        cx.run_until_parked();
        assert!(matches!(sent.act(), Some(NotesAction::PickAgain { .. })));
        view.update_in(cx, |view, window, _| assert!(view.focus.is_focused(window)));
        (view, sent, cx)
    }

    fn reply(view: &Entity<WatchWindow>, cx: &VisualTestContext) -> String {
        view.read_with(cx, |view, cx| {
            let unsent = view.notes.view.read(cx).unsent(cx);
            unsent.unwrap_or_default().into()
        })
    }

    /// The page opens a dialog.
    fn ask(view: &Entity<WatchWindow>, cx: &mut VisualTestContext) {
        view.update_in(cx, |view, window, cx| {
            view.update_control(asked(false), window);
            cx.notify();
        });
        cx.run_until_parked();
    }

    #[gpui::test]
    fn a_reply_gets_the_keys_back_when_the_watch_ends_during_its_pick(cx: &mut TestAppContext) {
        for (width, disconnected, dialog) in [
            (960., true, false),
            (960., false, false),
            (420., true, false),
            (420., false, true),
            (420., true, true),
        ] {
            let (view, _sent, cx) = picking_for_a_reply(width, 400., cx);
            if dialog {
                ask(&view, cx);
            }
            if disconnected {
                update(&view, &Frame::default(), Some("Lost."), Done::Ended, cx);
                cx.simulate_input("e");
            }
            let case = format!("{width}, {disconnected}, {dialog}");
            let typed = disconnected && !dialog;
            assert_eq!(reply(&view, cx).ends_with('e'), typed, "{case}");
            view.update_in(cx, |view, window, cx| {
                view.end("The tab was closed.".into(), window, cx);
            });
            cx.run_until_parked();
            assert!(cx.debug_bounds("note-field").is_some(), "hidden: {case}");
            cx.simulate_input(if typed { "r" } else { "er" });
            assert_eq!(reply(&view, cx), "Darker", "{case}");
        }
    }

    #[gpui::test]
    fn leaving_a_narrow_window_brings_back_the_reply_behind_the_page(cx: &mut TestAppContext) {
        let (view, mut sent, cx) = picking_for_a_reply(420., 400., cx);
        assert!(cx.debug_bounds("note-field").is_none(), "the page is there");
        assert!(!leaves(&view, cx));
        assert!(matches!(sent.act(), Some(NotesAction::Discard(_))));
        update(&view, &answered(false), None, Done::Annotate, cx);
        let list = view.read_with(cx, |view, _| {
            assert_eq!(view.stay_notice, Some(UNSENT));
            view.notes.scroll.bounds()
        });
        let field = cx.debug_bounds("note-field").expect("the reply is hidden");
        assert_eq!(field.intersect(&list), field, "{field:?} in {list:?}");
        cx.simulate_input("er");
        assert_eq!(reply(&view, cx), "Darker");

        // Beside the panel the pick goes on.
        let (view, mut sent, cx) = picking_for_a_reply(960., 650., cx);
        assert!(!leaves(&view, cx));
        assert!(sent.act().is_none(), "the pick ended");
        cx.simulate_input("er");
        assert_eq!(reply(&view, cx), "Darker");
    }

    #[gpui::test]
    fn a_pick_for_a_new_note_gives_no_keys_to_a_reply(cx: &mut TestAppContext) {
        let (view, mut sent, cx) = noted(960., 650., 100, cx);
        click(cx, "toggle-notes");
        update(&view, &answered(false), None, Done::Other, cx);
        click(cx, "note-reply-n1");
        cx.simulate_input("Dark");
        click(cx, "annotate");
        assert!(matches!(sent.act(), Some(NotesAction::Annotate(_))));
        update(&view, &answered(false), None, Done::Annotate, cx);
        view.update_in(cx, |view, window, _| assert!(view.focus.is_focused(window)));
    }

    #[gpui::test]
    fn a_later_reply_gets_no_keys_from_the_pick_of_one_that_is_gone(cx: &mut TestAppContext) {
        let (view, _sent, cx) = picking_for_a_reply(960., 650., cx);
        update(&view, &blank(), None, Done::Other, cx);
        update(&view, &answered(false), None, Done::Annotate, cx);
        click(cx, "note-reply-n1");
        view.update_in(cx, |view, window, cx| {
            view.focus.focus(window, cx);
            view.end("The tab was closed.".into(), window, cx);
        });
        cx.run_until_parked();
        view.update_in(cx, |view, window, _| assert!(view.focus.is_focused(window)));
    }

    #[gpui::test]
    fn escape_in_a_reply_ends_its_pick_and_keeps_the_words(cx: &mut TestAppContext) {
        let (view, mut sent, cx) = picking_for_a_reply(960., 650., cx);
        assert!(!leaves(&view, cx));
        cx.simulate_input("er");
        cx.simulate_keystrokes("escape");
        assert!(matches!(sent.act(), Some(NotesAction::Discard(_))));
        update(&view, &answered(false), None, Done::Annotate, cx);
        // Without a pick it does nothing.
        cx.simulate_keystrokes("escape");
        assert!(sent.act().is_none());
        cx.simulate_input("!");
        assert_eq!(reply(&view, cx), "Darker!");

        // The words of a new note are not the reply's to cancel.
        let mut frame = answered(false);
        pick(&mut frame, 100.);
        update(&view, &frame, None, Done::Annotate, cx);
        cx.simulate_input("Note");
        click(cx, "note-field");
        cx.simulate_keystrokes("escape");
        assert!(sent.act().is_none());
        assert_eq!(words(&view, cx), "Note");
    }

    #[gpui::test]
    fn leaving_under_a_dialog_of_the_page_keeps_the_pick_of_a_reply(cx: &mut TestAppContext) {
        let (view, mut sent, cx) = picking_for_a_reply(420., 400., cx);
        ask(&view, cx);
        assert!(!leaves(&view, cx));
        assert!(sent.act().is_none() && !sent.notes.is_closed());
        view.update_in(cx, |view, window, _| assert!(view.focus.is_focused(window)));
    }

    #[gpui::test]
    fn a_reply_whose_pick_ended_under_a_dialog_gets_the_keys_after_it(cx: &mut TestAppContext) {
        let (view, mut sent, cx) = picking_for_a_reply(420., 400., cx);
        ask(&view, cx);
        cx.simulate_keystrokes("escape");
        assert!(matches!(sent.act(), Some(NotesAction::Discard(_))));
        update(&view, &answered(false), None, Done::Annotate, cx);
        assert!(
            cx.debug_bounds("note-field").is_none(),
            "the dialog is there"
        );
        view.update_in(cx, |view, window, cx| {
            view.control_changed(super::super::Control::default(), window, cx);
            cx.notify();
        });
        cx.run_until_parked();
        cx.simulate_input("er");
        assert_eq!(reply(&view, cx), "Darker");
    }

    #[gpui::test]
    fn the_last_answers_of_an_ended_worker_count(cx: &mut TestAppContext) {
        let (view, mut sent, cx) = noted(960., 650., 100, cx);
        let (updates, updated) = mpsc::channel(2);
        let mut frame = blank();
        pick(&mut frame, 100.);
        update(&view, &frame, None, Done::Annotate, cx);
        cx.simulate_input("Make it green");
        click(cx, "add-note");
        let added = watched_notes::Update {
            frame: answered(false),
            error: None,
            done: Done::Add,
        };
        assert!(updates.try_send(added).is_ok());
        sent.notes.close();
        view.update(cx, |view, _| {
            view.notes.updates = Some(Rc::new(RefCell::new(updated)));
        });
        click(cx, "toggle-notes");
        view.read_with(cx, |view, _| assert!(view.notes.lost.is_empty()));
        assert!(cx.debug_bounds("note-reply-n1").is_some(), "it is listed");
    }

    #[tokio::test]
    async fn a_worker_that_panics_no_longer_counts() {
        let running = watch::Sender::default();
        let worker = counted(async { panic!("on purpose") }, running.subscribe());
        assert!(tokio::spawn(worker).await.is_err());
        let done = tokio::time::timeout(std::time::Duration::from_secs(1), running.closed());
        assert!(done.await.is_ok());
    }

    #[gpui::test]
    fn words_typed_after_add_are_not_taken(cx: &mut TestAppContext) {
        let (view, mut sent, cx) = noted(960., 650., 100, cx);
        let mut frame = blank();
        pick(&mut frame, 100.);
        update(&view, &frame, None, Done::Annotate, cx);
        cx.simulate_input("One");
        cx.simulate_keystrokes("ctrl-enter");
        assert!(matches!(sent.act(), Some(NotesAction::Queue { text, .. }) if text == "One"));
        cx.simulate_input(" two");
        cx.simulate_keystrokes("ctrl-enter ctrl-z");
        assert_eq!(words(&view, cx), "One", "the note would not have it");
        assert!(sent.act().is_none(), "it was added twice");
        update(&view, &frame, Some("The page is busy."), Done::Add, cx);
        cx.simulate_input(" two");
        assert_eq!(words(&view, cx), "One two");
        cx.simulate_keystrokes("ctrl-enter");
        assert!(matches!(sent.act(), Some(NotesAction::Queue { text, .. }) if text == "One two"));
    }

    #[gpui::test]
    fn an_ended_worker_gets_nothing_and_keeps_no_words(cx: &mut TestAppContext) {
        let runs = |view: &WatchWindow| view.notes.commands.as_ref().unwrap().is_closed();
        let (view, mut sent, cx) = noted(960., 650., 100, cx);
        let mut frame = blank();
        pick(&mut frame, 100.);
        update(&view, &frame, None, Done::Annotate, cx);
        cx.simulate_input("Make it green");
        // It ended, and the window has not heard yet.
        sent.notes.close();
        click(cx, "add-note");
        assert!(sent.act().is_none());
        view.read_with(cx, |view, _| {
            assert!(!runs(view), "another one runs");
            assert_eq!(view.notes.lost, ["Make it green"]);
        });

        let (view, mut sent, cx) = noted(960., 650., 100, cx);
        click(cx, "toggle-notes");
        update(&view, &answered(false), None, Done::Other, cx);
        click(cx, "note-reply-n1");
        cx.simulate_input("Darker");
        sent.notes.close();
        click(cx, "note-reply-send");
        view.read_with(cx, |view, cx| {
            assert!(!runs(view), "another one runs");
            let unsent = view.notes.view.read(cx).unsent(cx);
            assert_eq!(unsent.as_deref(), Some("Darker"));
        });
    }

    #[gpui::test]
    fn an_add_the_worker_never_read_keeps_its_words(cx: &mut TestAppContext) {
        let (view, _sent, cx) = noted(960., 650., 100, cx);
        let mut frame = blank();
        pick(&mut frame, 100.);
        update(&view, &frame, None, Done::Annotate, cx);
        cx.simulate_input("Make it green");
        click(cx, "add-note");
        update(&view, &Frame::default(), None, Done::Ended, cx);
        view.read_with(cx, |view, _| {
            assert_eq!(view.notes.lost, ["Make it green"]);
            assert!(view.notes.commands.is_none() && !view.annotating());
        });
    }

    #[gpui::test]
    fn a_dialog_of_the_page_never_traps_the_person(cx: &mut TestAppContext) {
        for words in ["", "Make it green"] {
            let (view, mut sent, cx) = noted(960., 650., 100, cx);
            let mut frame = blank();
            pick(&mut frame, 100.);
            update(&view, &frame, None, Done::Annotate, cx);
            cx.simulate_input(words);
            let beside = cx.debug_bounds("note-editor").unwrap();
            view.update_in(cx, |view, window, cx| {
                view.update_control(asked(false), window);
                cx.notify();
            });
            cx.run_until_parked();
            let editor = cx.debug_bounds("note-editor").unwrap();
            let page = view.read_with(cx, |view, _| view.page_bounds.get());
            assert!(page.intersects(&beside) && !page.intersects(&editor));
            view.read_with(cx, |view, cx| {
                let advice = view.dialog_advice(cx);
                assert!(advice.to_lowercase().contains("cancel"), "{advice}");
                assert_eq!(advice.contains("Copy your note"), !words.is_empty());
            });
            // The service refuses an Add under the dialog.
            click(cx, "add-note");
            cx.simulate_keystrokes("ctrl-enter");
            cx.simulate_click(page.center(), Modifiers::none());
            assert!(sent.act().is_none());
            assert_eq!(leaves(&view, cx), words.is_empty());
            if words.is_empty() {
                continue;
            }
            click(cx, "cancel-note");
            assert!(matches!(sent.act(), Some(NotesAction::Discard(_))));
            update(&view, &blank(), None, Done::Other, cx);
            view.read_with(cx, |view, cx| {
                assert!(!view.annotating() && view.notes.unsent(cx).is_none());
                assert_eq!(view.dialog_advice(cx), "Take control to answer.");
            });
            assert!(sent.page.try_recv().is_err(), "the page got input");
            assert!(leaves(&view, cx));
        }
    }

    #[gpui::test]
    fn typing_in_the_panel_never_reaches_a_driven_page(cx: &mut TestAppContext) {
        let (view, mut sent, cx) = noted(960., 650., 100, cx);
        click(cx, "toggle-notes");
        update(&view, &answered(false), None, Done::Other, cx);
        drive(&view, cx);
        click(cx, "note-reply-n1");
        while sent.page.try_recv().is_ok() {}
        cx.simulate_input("Hi");
        cx.simulate_keystrokes("backspace alt-left f5");
        assert!(sent.page.try_recv().is_err(), "the page got a key");
        assert_eq!(reply(&view, cx), "H");
        // The field goes, and the words stay.
        let mut elsewhere = answered(false);
        elsewhere.tabs = Frame::default().tabs;
        update(&view, &elsewhere, None, Done::Other, cx);
        while cx.debug_bounds("note-field").is_some() {
            click(cx, "notes-other-tabs");
        }
        cx.simulate_keystrokes("backspace ctrl-v");
        assert!(sent.page.try_recv().is_err(), "the page got a key");
        assert_eq!(reply(&view, cx), "H");
    }

    /// The first Link in a window: nothing of the chooser was drawn before.
    #[gpui::test]
    fn the_first_link_by_keyboard_goes_on_by_keyboard(cx: &mut TestAppContext) {
        let (view, mut sent, cx) = noted(960., 650., 100, cx);
        let frame = two_waiting();
        update(&view, &frame, None, Done::Other, cx);
        click(cx, "toggle-notes");
        let press = |cx: &mut VisualTestContext, key: &'static str| {
            cx.simulate_keystrokes(key);
            cx.simulate_event(gpui::KeyUpEvent {
                keystroke: gpui::Keystroke::parse(key).unwrap(),
            });
            cx.run_until_parked();
        };
        view.update_in(cx, |view, window, cx| view.notes.focus[0].focus(window, cx));
        cx.run_until_parked();
        // Edit and Link of the first card: with no draft, Send is no stop.
        for _ in 0..2 {
            press(cx, "tab");
        }
        press(cx, "enter");
        assert!(cx.debug_bounds("notes-link-confirm").is_some());
        assert!(sent.page.try_recv().is_err(), "the page got a key");
        view.update_in(cx, |view, window, cx| {
            assert!(view.notes.has_keys(window, cx), "the panel lost the keys");
        });
        for key in ["tab", "tab", "tab", "space"] {
            press(cx, key);
        }
        click(cx, "notes-link-confirm");
        assert!(matches!(sent.act(), Some(NotesAction::Link { notes, .. }) if notes.len() == 2));
    }

    #[gpui::test]
    fn escape_ends_choosing_with_the_keys_outside_the_panel(cx: &mut TestAppContext) {
        let (view, mut sent, cx) = noted(960., 650., 100, cx);
        update(&view, &two_waiting(), None, Done::Other, cx);
        click(cx, "toggle-notes");
        click(cx, "note-link-n1");
        view.update_in(cx, |view, window, cx| view.focus.focus(window, cx));
        cx.run_until_parked();
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert!(cx.debug_bounds("notes-link-confirm").is_none());
        assert!(sent.page.try_recv().is_err(), "the page got a key");
    }

    #[gpui::test]
    fn unlink_leaves_the_keys_with_the_editor_or_the_pick(cx: &mut TestAppContext) {
        let (view, mut sent, cx) = noted(960., 650., 100, cx);
        let mut frame = two_waiting();
        let mut notes = frame.notes().items().to_vec();
        for note in &mut notes {
            note.group = Some("n1".into());
        }
        frame.notes = NotesFrame::for_panel_test(notes, None);
        update(&view, &frame, None, Done::Other, cx);
        click(cx, "toggle-notes");
        click(cx, "annotate");
        assert!(matches!(sent.act(), Some(NotesAction::Annotate(_))));
        click(cx, "note-unlink-n1");
        assert!(matches!(sent.act(), Some(NotesAction::Unlink(_))));
        view.update_in(cx, |view, window, cx| {
            assert!(
                view.focus.is_focused(window),
                "a starting pick lost the keys"
            );
            (view.notes.view).update(cx, |view, cx| view.finish_group(None, cx));
        });

        pick(&mut frame, 100.);
        update(&view, &frame, None, Done::Annotate, cx);
        cx.simulate_keystrokes("ctrl-alt-p");
        // The group shows until the service has answered, as here.
        click(cx, "note-unlink-n1");
        assert!(matches!(sent.act(), Some(NotesAction::Unlink(note)) if note == "n1"));
        view.update(cx, |view, cx| {
            (view.notes.view).update(cx, |view, cx| view.finish_group(None, cx));
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("down");
        assert!(matches!(
            sent.notes.try_recv(),
            Ok(Command::Input(DriveInput::Key { key })) if key == "ArrowDown"
        ));

        cx.simulate_keystrokes("ctrl-alt-p");
        click(cx, "note-unlink-n1");
        assert!(matches!(sent.act(), Some(NotesAction::Unlink(_))));
        cx.simulate_input("Green");
        assert_eq!(words(&view, cx), "Green");
    }

    fn two_waiting() -> Frame {
        let mut frame = answered(false);
        let mut first = frame.notes().items()[0].clone();
        first.status = NoteStatus::Open;
        first.url = frame.active().unwrap().url.clone();
        first.answer = None;
        let second = Note {
            note: "n2".into(),
            ..first.clone()
        };
        frame.notes = NotesFrame::for_panel_test(vec![first, second], None);
        frame
    }

    #[gpui::test]
    fn note_linking_fits_a_small_watch_window_at_150_percent(cx: &mut TestAppContext) {
        let (view, mut sent, cx) = noted(420., 260., 150, cx);
        let frame = two_waiting();
        update(&view, &frame, None, Done::Other, cx);
        click(cx, "toggle-notes");
        click(cx, "note-link-n1");
        let screen = gpui::Bounds::new(point(px(0.), px(0.)), size(px(420.), px(260.)));
        for selector in ["notes-link-cancel", "notes-link-confirm", "note-choose-n1"] {
            let bounds = cx.debug_bounds(selector).expect(selector);
            assert_eq!(bounds.intersect(&screen), bounds, "{selector}");
        }
        cx.simulate_keystrokes("tab tab tab");
        cx.simulate_keystrokes("space");
        cx.simulate_event(gpui::KeyUpEvent {
            keystroke: gpui::Keystroke::parse("space").unwrap(),
        });
        cx.run_until_parked();
        click(cx, "notes-link-confirm");
        assert!(matches!(sent.act(), Some(NotesAction::Link { notes, open })
            if notes == ["n1", "n2"] && open == "n1"));
        cx.update(|_, cx| theme::set_interface_size(100, cx));
    }

    #[gpui::test]
    fn the_smallest_window_reaches_every_button(cx: &mut TestAppContext) {
        // The second is what a frame of its own leaves of the first.
        for (width, height) in [(420., 260.), (378., 218.)] {
            for percent in [100, 125, 150] {
                reaches_every_button(width, height, percent, cx);
            }
        }
    }

    fn reaches_every_button(width: f32, height: f32, percent: u32, cx: &mut TestAppContext) {
        let (view, mut sent, cx) = noted(width, height, percent, cx);
        let window = gpui::Bounds::new(point(px(0.), px(0.)), size(px(width), px(height)));
        let case = format!("{width}x{height} at {percent}%");
        let inside = |cx: &mut VisualTestContext, selector: &'static str| {
            let bounds = cx.debug_bounds(selector).expect(selector);
            assert_eq!(bounds.intersect(&window), bounds, "{selector}, {case}");
            bounds
        };
        let mut frame = blank();
        pick(&mut frame, 100.);
        update(&view, &frame, None, Done::Annotate, cx);
        cx.simulate_input("Make it green");
        for error in [
            None,
            Some("Your last click picked nothing. Check the element."),
        ] {
            update(&view, &frame, error, Done::Add, cx);
            let editor = inside(cx, "note-editor");
            let header = inside(cx, "note-editor-header");
            assert!(
                !header.is_empty() && header.intersect(&editor) == header,
                "{case}"
            );
            for button in ["cancel-note", "add-note", "annotate"] {
                let button = inside(cx, button);
                assert!(!button.is_empty(), "{case}");
            }
            for button in ["cancel-note", "add-note"] {
                let button = inside(cx, button);
                assert_eq!(button.intersect(&editor), button, "{case}");
            }
            let (page, element) = view.read_with(cx, |view, _| {
                let page = view.page_bounds.get();
                let [x, y, width, height] = view_rect(
                    [100., 20., 80., 30.],
                    [page.size.width, page.size.height].map(f64::from),
                    [800., 400.],
                )
                .unwrap()
                .map(|side| px(side as f32));
                let at = page.origin + point(x, y);
                (page, gpui::Bounds::new(at, size(width, height)))
            });
            assert!(page.size.height >= px(50.), "{page:?}, {case}");
            assert!(page.size.width >= px(100.), "{page:?}, {case}");
            assert!(
                !editor.intersects(&element),
                "it covers its element, {case}"
            );
        }
        update(&view, &answered(true), None, Done::Add, cx);
        // What is over the notes goes on a click.
        for bar in ["close-notice", "dismiss-lost-note"] {
            inside(cx, bar);
            click(cx, bar);
        }
        click(cx, "toggle-notes");
        inside(cx, "send-notes");
        inside(cx, "toggle-notes");
        let panel = inside(cx, "notes");
        let room = px(width) - PageSidebar::width(true);
        assert!(panel.size.width >= room - px(2.), "{panel:?}, {case}");
        let scrolled_to = |cx: &mut VisualTestContext, selector: &'static str| {
            let by = panel.center().y - cx.debug_bounds(selector).expect(selector).center().y;
            view.update(cx, |view, cx| {
                let scroll = &view.notes.scroll;
                scroll.set_offset(scroll.offset() + point(px(0.), by));
                cx.notify();
            });
            cx.run_until_parked();
            click(cx, selector);
        };
        scrolled_to(cx, "note-reply-n1");
        cx.simulate_input("Darker");
        // Leaving is refused, and the words are in view.
        view.update(cx, |view, cx| {
            view.notes.scroll.set_offset(Point::default());
            cx.notify();
        });
        cx.run_until_parked();
        assert!(!leaves(&view, cx));
        cx.run_until_parked();
        let list = view.read_with(cx, |view, _| view.notes.scroll.bounds());
        let field = cx.debug_bounds("note-field").unwrap();
        let seen = field.intersect(&list).size.height;
        let whole = field.size.height.min(list.size.height);
        assert!(seen > whole - px(1.), "{field:?} in {list:?}, {case}");
        click(cx, "close-notice");
        scrolled_to(cx, "note-reply-send");
        assert!(
            matches!(sent.act(), Some(NotesAction::Reply { .. })),
            "{case}"
        );
        scrolled_to(cx, "note-before-n1");
        for mode in [
            "capture-before",
            "capture-after",
            "compare-side",
            "compare-divider",
        ] {
            inside(cx, mode);
            click(cx, mode);
            for button in ["zoom-out", "zoom-in", "close-capture"] {
                inside(cx, button);
            }
        }
        click(cx, "close-capture");
        view.read_with(cx, |view, _| assert!(view.notes.viewer.is_none(), "{case}"));
    }

    /// Presses `keys` until the focus is back where it was after the first
    /// press. Returns the stops of the notes' list it was on, and how many
    /// others there are.
    fn around(
        view: &Entity<WatchWindow>,
        keys: &'static str,
        cx: &mut VisualTestContext,
    ) -> (Vec<String>, usize) {
        let (mut seen, mut stops) = (Vec::new(), Vec::new());
        loop {
            press_keys(cx, keys);
            let focus = cx.update(|window, cx| window.focused(cx)).unwrap();
            if seen.contains(&focus) {
                assert!(
                    seen.len() > 1 && seen[0] == focus,
                    "{keys} stays at {stops:?}"
                );
                let others = seen.len() - stops.len();
                return (stops, others);
            }
            seen.push(focus.clone());
            let (list, stop) = view.read_with(cx, |view, cx| {
                let stop = view.notes.view.read(cx).stop_of(&focus);
                (view.notes.scroll.bounds(), stop)
            });
            let Some(stop) = stop else { continue };
            let bounds = cx.debug_bounds(stop.clone().leak()).expect("it is drawn");
            let whole = bounds.size.height.min(list.size.height);
            let shows = bounds.intersect(&list).size.height;
            assert!(shows > whole - px(1.), "{stop} at {bounds:?} in {list:?}");
            stops.push(stop);
        }
    }

    #[gpui::test]
    fn tab_goes_around_the_window_and_shows_where_it_is(cx: &mut TestAppContext) {
        for driving in [false, true] {
            let (view, _sent, cx) = noted(420., 260., 150, cx);
            update(&view, &answered(true), None, Done::Other, cx);
            click(cx, "toggle-notes");
            if driving {
                drive(&view, cx);
                // Neither what no editor took up nor a press that ended
                // elsewhere keeps the list from scrolling.
                view.update(cx, |view, cx| {
                    view.notes.view.update(cx, |view, cx| view.reveal_edit(cx));
                });
                let list = view.read_with(cx, |view, _| view.notes.scroll.bounds());
                let right = gpui::MouseButton::Right;
                cx.simulate_mouse_down(list.center(), right, Modifiers::none());
                cx.simulate_mouse_up(point(px(2.), px(2.)), right, Modifiers::none());
            }
            view.update_in(cx, |view, window, cx| view.notes.focus[0].focus(window, cx));
            let (mut stops, others) = around(&view, "tab", cx);
            let order = ["go", "before", "after", "status", "reply"];
            assert_eq!(stops, order.map(|stop| format!("note-{stop}-n1")));
            // The control, the panel's button, and on the rail the start page,
            // a new tab and the sessions; and what waits for the agent's
            // control, to record and to annotate.
            assert_eq!(others, if driving { 5 } else { 7 });
            stops.reverse();
            assert_eq!(around(&view, "shift-tab", cx), (stops, others));
        }
    }

    /// Presses Tab until `there` is so of the window.
    fn tab_until(
        view: &Entity<WatchWindow>,
        cx: &mut VisualTestContext,
        there: impl Fn(&WatchWindow, &Window, &App) -> bool,
    ) {
        for _ in 0..20 {
            press_keys(cx, "tab");
            if view.update_in(cx, |view, window, cx| there(view, window, cx)) {
                return;
            }
        }
        panic!("Tab does not come there");
    }

    fn stop_is<'a>(stop: &'a str) -> impl Fn(&WatchWindow, &Window, &App) -> bool + 'a {
        move |view, window, cx| {
            let stop_of = |focus| view.notes.view.read(cx).stop_of(&focus);
            window.focused(cx).and_then(stop_of).as_deref() == Some(stop)
        }
    }

    #[gpui::test]
    fn a_driven_page_gets_keys_only_when_it_shows_and_has_the_focus(cx: &mut TestAppContext) {
        let page_keys = |sent: &mut Sent| {
            let commands = std::iter::from_fn(|| sent.page.try_recv().ok());
            let keys = commands.filter_map(|command| match command {
                PageCommand::Input(DriveInput::Key { key }) => Some(key),
                PageCommand::Paste { .. } => Some("paste".to_owned()),
                _ => None,
            });
            keys.collect::<Vec<_>>()
        };
        let (view, mut sent, cx) = noted(960., 650., 100, cx);
        click(cx, "toggle-notes");
        drive(&view, cx);
        view.update_in(cx, |view, window, cx| view.notes.focus[0].focus(window, cx));
        press_keys(cx, "tab delete ctrl-v left");
        assert_eq!(page_keys(&mut sent), [""; 0], "a button has the keys");
        tab_until(&view, cx, |view, window, _| view.focus.is_focused(window));
        press_keys(cx, "tab delete ctrl-v");
        assert_eq!(page_keys(&mut sent), ["Tab", "Delete", "paste"]);
        // The notes cover it.
        cx.simulate_resize(size(px(420.), px(650.)));
        cx.run_until_parked();
        press_keys(cx, "delete");
        assert_eq!(page_keys(&mut sent), [""; 0]);
        press_keys(cx, "tab");
        assert!(!view.update_in(cx, |view, window, _| view.focus.is_focused(window)));
    }

    #[gpui::test]
    fn tab_shows_each_note_to_link_in_the_smallest_window(cx: &mut TestAppContext) {
        let (view, _sent, cx) = noted(420., 260., 150, cx);
        update(&view, &two_waiting(), None, Done::Other, cx);
        click(cx, "toggle-notes");
        tab_until(&view, cx, stop_is("note-link-n1"));
        press_keys(cx, "enter");
        for id in ["n1", "n2"] {
            let stop = format!("note-choose-{id}");
            tab_until(&view, cx, |view, window, cx| {
                let panel = view.notes.view.read(cx);
                panel
                    .stop(&stop.clone().into(), cx)
                    .contains_focused(window, cx)
            });
            let list = view.read_with(cx, |view, _| view.notes.scroll.bounds());
            let selector = if id == "n1" {
                "note-choose-n1"
            } else {
                "note-choose-n2"
            };
            let bounds = cx.debug_bounds(selector).expect(selector);
            assert_eq!(bounds.intersect(&list), bounds, "{selector} in {list:?}");
        }
        press_keys(cx, "space escape");
        assert!(cx.debug_bounds("notes-link-confirm").is_none());
    }

    #[gpui::test]
    fn escape_from_a_button_answers_a_dialog_of_the_page(cx: &mut TestAppContext) {
        use std::time::Duration;
        let (view, mut sent, cx) = noted(960., 650., 100, cx);
        drive(&view, cx);
        view.update_in(cx, |view, window, cx| {
            view.focus.focus(window, cx);
            window.focus_next(cx);
            assert!(!view.focus.is_focused(window) && !view.notes.has_keys(window, cx));
            view.update_control(asked(true), window);
            cx.notify();
        });
        cx.run_until_parked();
        let started = std::time::Instant::now();
        while !view.read_with(cx, |view, _| view.can_answer()) {
            assert!(started.elapsed() < Duration::from_secs(20));
            std::thread::sleep(Duration::from_millis(20));
        }
        while sent.page.try_recv().is_ok() {}
        press_keys(cx, "escape");
        let answer = sent.page.try_recv();
        assert!(matches!(
            answer,
            Ok(PageCommand::Answer { accept: false, .. })
        ));
    }

    #[gpui::test]
    fn tab_comes_back_to_a_pick(cx: &mut TestAppContext) {
        let (view, mut sent, cx) = noted(960., 650., 100, cx);
        click(cx, "annotate");
        assert!(matches!(sent.act(), Some(NotesAction::Annotate(_))));
        press_keys(cx, "tab down");
        assert!(sent.notes.try_recv().is_err(), "a button has the keys");
        tab_until(&view, cx, |view, window, _| view.focus.is_focused(window));
        press_keys(cx, "down");
        assert!(matches!(sent.notes.try_recv(), Ok(Command::Input(_))));
    }

    #[gpui::test]
    fn the_address_takes_the_keys_from_a_button(cx: &mut TestAppContext) {
        let (view, _sent, cx) = noted(960., 650., 100, cx);
        click(cx, "toggle-notes");
        drive(&view, cx);
        view.update_in(cx, |view, window, cx| view.notes.focus[0].focus(window, cx));
        press_keys(cx, "tab");
        assert!(!view.update_in(cx, |view, window, _| view.focus.is_focused(window)));
        press_keys(cx, "ctrl-l");
        let browser = window_frame(cx);
        assert!(browser.update_in(cx, |browser, window, cx| {
            browser.address.read(cx).has_focus(window, cx)
        }));
    }

    #[gpui::test]
    fn a_late_answer_takes_no_keys_from_where_the_person_went_on(cx: &mut TestAppContext) {
        let (view, _sent, cx) = noted(960., 650., 100, cx);
        update(&view, &answered(false), None, Done::Other, cx);
        click(cx, "toggle-notes");
        click(cx, "note-reply-n1");
        cx.simulate_input("Darker");
        press_keys(cx, "ctrl-enter tab");
        let on = cx.update(|window, cx| window.focused(cx));
        update(&view, &answered(false), None, Done::Edit, cx);
        assert!(cx.debug_bounds("note-field").is_none());
        assert_eq!(cx.update(|window, cx| window.focused(cx)), on);
    }

    #[gpui::test]
    fn the_words_and_what_escape_says_of_them_show_in_the_smallest_window(cx: &mut TestAppContext) {
        let (view, _sent, cx) = noted(420., 260., 150, cx);
        update(&view, &answered(true), None, Done::Other, cx);
        click(cx, "toggle-notes");
        let shows = |cx: &mut VisualTestContext, selector: &'static str| {
            let list = view.read_with(cx, |view, _| view.notes.scroll.bounds());
            let bounds = cx.debug_bounds(selector).expect(selector);
            let whole = bounds.size.height.min(list.size.height);
            let shows = bounds.intersect(&list).size.height;
            assert!(shows > whole - px(1.), "{selector}: {bounds:?} in {list:?}");
        };
        let reply = view.update(cx, |view, cx| {
            let panel = view.notes.view.read(cx);
            panel.stop(&"note-reply-n1".into(), cx)
        });
        cx.update(|window, cx| reply.focus(window, cx));
        press_keys(cx, "enter");
        cx.simulate_input("Darker");
        press_keys(cx, "escape");
        shows(cx, "note-kept");
        let list = view.read_with(cx, |view, _| view.notes.scroll.bounds());
        let field = cx.debug_bounds("note-field").unwrap();
        let below = list.bottom() - field.top();
        assert!(
            field.top() >= list.top() && below >= theme::ui(20.),
            "{field:?} in {list:?}"
        );
        cx.simulate_input("!");
        shows(cx, "note-field");
        // Leaving is refused from afar.
        view.update_in(cx, |view, window, cx| {
            view.notes.scroll.set_offset(Point::default());
            view.focus.focus(window, cx);
        });
        cx.run_until_parked();
        press_keys(cx, "ctrl-t");
        shows(cx, "note-field");
    }

    #[gpui::test]
    fn a_press_opens_a_capture_that_shows_only_in_part(cx: &mut TestAppContext) {
        let (view, _sent, cx) = noted(420., 260., 150, cx);
        update(&view, &answered(true), None, Done::Other, cx);
        click(cx, "toggle-notes");
        let capture = cx.debug_bounds("note-before-n1").unwrap();
        let list = view.read_with(cx, |view, _| view.notes.scroll.bounds());
        // Its top line is the list's last one.
        let by = list.bottom() - px(8.) - capture.top();
        view.update(cx, |view, cx| {
            view.notes.scroll.set_offset(point(px(0.), by));
            cx.notify();
        });
        cx.run_until_parked();
        let at = point(capture.center().x, list.bottom() - px(4.));
        let button = gpui::MouseButton::Left;
        cx.simulate_mouse_down(at, button, Modifiers::none());
        cx.run_until_parked();
        assert_eq!(
            view.read_with(cx, |view, _| view.notes.scroll.offset().y),
            by
        );
        cx.simulate_mouse_up(at, button, Modifiers::none());
        cx.run_until_parked();
        assert!(view.read_with(cx, |view, _| view.notes.viewer.is_some()));
    }

    #[gpui::test]
    fn keys_alone_write_a_reply_and_come_back_to_its_button(cx: &mut TestAppContext) {
        let (view, mut sent, cx) = noted(420., 260., 150, cx);
        update(&view, &answered(false), None, Done::Other, cx);
        click(cx, "toggle-notes");
        tab_until(&view, cx, stop_is("note-reply-n1"));
        press_keys(cx, "enter");
        cx.simulate_input("Darker");
        press_keys(cx, "tab shift-tab");
        cx.simulate_input("!");
        assert_eq!(reply(&view, cx), "Darker!");
        tab_until(&view, cx, stop_is("note-reply-send"));
        press_keys(cx, "enter");
        assert!(matches!(sent.act(), Some(NotesAction::Reply { .. })));
        update(&view, &answered(false), None, Done::Edit, cx);
        assert!(cx.debug_bounds("note-field").is_none());
        assert!(view.update_in(cx, |view, window, cx| {
            stop_is("note-reply-n1")(view, window, cx)
        }));
        // A control that goes leaves the keys to the panel around it.
        update(&view, &blank(), None, Done::Other, cx);
        assert!(view.update_in(cx, |view, window, _| {
            view.notes.focus[0].is_focused(window)
        }));
    }

    #[gpui::test]
    fn only_a_chromium_tab_offers_notes(cx: &mut TestAppContext) {
        let (view, _sent, cx) = noted(960., 650., 100, cx);
        assert!(cx.debug_bounds("annotate").is_some());
        view.update(cx, |view, cx| {
            view.chromium = false;
            cx.notify();
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("annotate").is_none());
        assert!(cx.debug_bounds("toggle-notes").is_none());
    }
}
