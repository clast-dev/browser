use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

use clast_browser_sdk::{Note, NoteAnswer, NoteRound, NoteStatus, Tab};
use gpui::{
    AnyView, App, AppContext as _, Bounds, Context, Div, ElementId, Entity, EventEmitter,
    FocusHandle, Focusable as _, Image, ImageFormat, ObjectFit, Pixels, Point, ScrollHandle,
    SharedString, Stateful, StyledImage as _, Subscription, Window, div, img, point, prelude::*,
    px,
};
use gpui_component::{
    ActiveTheme as _, Disableable as _, Selectable as _, Sizable as _, StyledExt as _,
    button::{Button, ButtonVariants as _},
    input::{Escape, InputEvent, Textarea, TextareaState},
    tooltip::Tooltip,
};
use gpui_kit_assets::IconName;

use super::{leaves_on_tab, theme};
use crate::notes::RoundCapture;
use crate::{Frame, NotesAction, TabRow};

mod linking;
use linking::LinkChoice;

/// Builds the hint a window wants to show beside the page.
pub(crate) type NotesHint = fn(&str, &mut Window, &mut App) -> AnyView;

/// Facts about the window and the tab on show.
#[derive(Default)]
pub(crate) struct NotesFacts {
    pub shown: Option<Tab>,
    pub can_act: bool,
    pub repick_blocked: Option<&'static str>,
    /// An agent would get a note sent on the tab.
    pub agent: bool,
    /// So would one that reads the notes of every tab, whenever they were sent.
    pub joined: bool,
    pub shareable: bool,
    pub conn: Option<u64>,
    pub stays_on_tab: bool,
    /// A window can keep one scroll position while it swaps between Notes views.
    pub scroll: Option<ScrollHandle>,
    /// The window opens a menu for [`NotesEvent::SendMenu`].
    pub send_menu: bool,
    /// The panel fills what the window gives it instead of sizing itself.
    pub fills: bool,
}

#[derive(Clone)]
pub(crate) struct HandoverTarget {
    pub tab: Option<Tab>,
    pub conn: Option<u64>,
}

#[derive(Clone)]
pub(crate) struct OpenCapture {
    pub text: String,
    pub images: [Option<Arc<Image>>; 2],
    pub comparison: Result<(), &'static str>,
    pub after: bool,
    pub focus: FocusHandle,
}

#[derive(Clone)]
pub(crate) enum NotesEvent {
    Act(NotesAction),
    SelectTab(Tab),
    Handover(HandoverTarget, HandoverWay),
    SendMenu {
        target: HandoverTarget,
        at: Point<Pixels>,
        items: [(String, bool); 2],
    },
    OpenCapture(OpenCapture),
    FocusField(FocusHandle),
}

impl EventEmitter<NotesEvent> for NotesView {}

pub(crate) struct NotesView {
    frame: Frame,
    facts: NotesFacts,
    hint: NotesHint,
    /// The window's keys that pick an element for a reply.
    pick_keys: Option<&'static str>,
    /// The Other tabs group is expanded; it starts collapsed.
    others: bool,
    /// Scrolls the field of the edit into view the next time it is drawn.
    reveal: Rc<Cell<bool>>,
    /// The same for what Escape says of the words in it.
    reveal_kept: Rc<Cell<bool>>,
    edit: Option<NoteEdit>,
    images: HashMap<String, AnswerImage>,
    /// Originals stay cached across answer changes.
    pinned: HashMap<String, AnswerImage>,
    history_open: HashSet<String>,
    round_images: HashMap<(String, u64), AnswerImage>,
    /// What was picked again for a request, by note and pick.
    picked: HashMap<(String, u64), AnswerImage>,
    /// The reply's pick is over: its field gets the keys back.
    refocus: bool,
    /// What Tab reaches in the list, by its id. A thumbnail keeps its own when
    /// an answer is replaced while its capture is open.
    stops: RefCell<HashMap<SharedString, FocusHandle>>,
    /// Which of it had the keys when the list was last drawn.
    followed: Rc<RefCell<Option<FocusHandle>>>,
    /// The left mouse button is down in the list.
    pressed: Rc<Cell<bool>>,
    link_choice: Option<LinkChoice>,
    link_focus: Option<FocusHandle>,
    restore_link_focus: bool,
    /// The window asked for a pick that no frame has yet.
    pub(crate) pick_starts: bool,
    /// The panel's shown tab when the service call was sent, including no tab.
    group_pending: Option<Option<Tab>>,
    group_error: Option<String>,
}

struct Composer {
    editor: Entity<TextareaState>,
    _events: Subscription,
}

/// Words in the panel that were not saved or sent.
pub(crate) struct Unsent {
    /// The address of the page their note is on.
    pub page: String,
    pub text: SharedString,
    pub reply: bool,
    /// The service has not answered yet whether it took them.
    pub pending: bool,
}

struct NoteEdit {
    note: String,
    revision: u64,
    kind: EditorKind,
    input: Composer,
    pending: bool,
    error: Option<String>,
    /// Escape was pressed on words that are not saved.
    kept: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EditorKind {
    Edit,
    Reply,
}

impl EditorKind {
    fn revision(self, note: &Note) -> Option<u64> {
        match self {
            Self::Edit => editable_revision(note),
            Self::Reply
                if note.round.is_some()
                    && matches!(note.status, NoteStatus::Answered | NoteStatus::Resolved) =>
            {
                note.request_revision
            }
            Self::Reply => None,
        }
    }
}

#[derive(Clone, Copy)]
enum CaptureTarget {
    Pinned,
    Answer,
    Round(u64),
    /// Picked again for the request of an earlier round, else the current one.
    Pick {
        pick: u64,
        round: Option<u64>,
    },
}

impl CaptureTarget {
    /// The id of its thumbnail on `note`.
    fn id(self, note: &str) -> SharedString {
        match self {
            Self::Pinned => format!("note-before-{note}"),
            Self::Answer => format!("note-after-{note}"),
            Self::Round(round) => format!("note-round-{note}-{round}"),
            Self::Pick { pick, round } => {
                format!("note-pick-{note}-{pick}-{}", round.unwrap_or_default())
            }
        }
        .into()
    }
}

fn editable_revision(note: &Note) -> Option<u64> {
    if note.legacy_locked || !matches!(note.status, NoteStatus::Draft | NoteStatus::Open) {
        return None;
    }
    note.request_revision
}

fn edit_lock_reason(note: &Note) -> Option<&'static str> {
    if note.legacy_locked {
        Some("Read-only because an older agent received this note.")
    } else if note.request_revision.is_none() {
        Some("Update the browser service to edit this note.")
    } else {
        None
    }
}

/// How the person hands a tab's notes to an agent.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum HandoverWay {
    /// To the agents that work here.
    Send,
    /// With a code for a new agent, which gets the notes when it claims the
    /// tab.
    Copy,
}

impl HandoverWay {
    pub(crate) const ALL: [Self; 2] = [Self::Send, Self::Copy];
}

/// The notes of the tab the Notes panel shows, as its Send buttons see them.
#[derive(Clone)]
struct Handover {
    target: HandoverTarget,
    /// An agent would get a sent note.
    agent: bool,
    /// A code can hand the tab to a new agent: not an agent's own tab.
    shareable: bool,
    drafts: usize,
    /// Sent, and no agent took them on yet.
    waiting: usize,
    /// The window can act, and no draft of the tab is being edited.
    ready: bool,
}

impl Handover {
    fn of(view: &NotesView, tab: Option<&Tab>, notes: &[&Note]) -> Self {
        let count = |status| notes.iter().filter(|note| note.status == status).count();
        let editing = view.edit.as_ref().is_some_and(|edit| {
            notes
                .iter()
                .any(|note| note.note == edit.note && note.status == NoteStatus::Draft)
        });
        Self {
            target: HandoverTarget {
                tab: tab.cloned(),
                conn: view.facts.conn,
            },
            agent: view.facts.agent,
            shareable: view.facts.shareable,
            drafts: count(NoteStatus::Draft),
            waiting: count(NoteStatus::Open),
            ready: view.facts.can_act && !editing,
        }
    }

    /// What the button itself does: nobody receives a Send without an agent.
    fn main(&self) -> HandoverWay {
        if self.agent {
            HandoverWay::Send
        } else {
            HandoverWay::Copy
        }
    }

    /// The label of `way`, and whether it can be used now.
    fn item(&self, way: HandoverWay) -> (String, bool) {
        match way {
            HandoverWay::Send if self.drafts == 0 => ("Send".to_owned(), false),
            HandoverWay::Send => (format!("Send {} from this tab", self.drafts), self.ready),
            HandoverWay::Copy => {
                let notes = self.drafts + self.waiting > 0;
                (
                    "Copy for Agent".to_owned(),
                    self.ready && self.shareable && self.target.conn.is_some() && notes,
                )
            }
        }
    }
}

struct AnswerImage {
    png: Arc<Vec<u8>>,
    image: Arc<Image>,
}

impl AnswerImage {
    fn new(png: &Arc<Vec<u8>>) -> Self {
        Self {
            png: png.clone(),
            image: Arc::new(Image::from_bytes(ImageFormat::Png, png.as_ref().clone())),
        }
    }
}

impl NotesView {
    pub(crate) fn new(hint: Option<NotesHint>, pick_keys: Option<&'static str>) -> Self {
        Self {
            frame: Frame::default(),
            facts: NotesFacts::default(),
            hint: hint
                .unwrap_or(|text, window, cx| Tooltip::new(text.to_owned()).build(window, cx)),
            pick_keys,
            others: false,
            reveal: Rc::default(),
            reveal_kept: Rc::default(),
            edit: None,
            images: HashMap::new(),
            pinned: HashMap::new(),
            history_open: HashSet::new(),
            round_images: HashMap::new(),
            picked: HashMap::new(),
            refocus: false,
            stops: RefCell::default(),
            followed: Rc::default(),
            pressed: Rc::default(),
            link_choice: None,
            link_focus: None,
            restore_link_focus: false,
            pick_starts: false,
            group_pending: None,
            group_error: None,
        }
    }

    pub(crate) fn stop(&self, id: &SharedString, cx: &App) -> FocusHandle {
        let mut stops = self.stops.borrow_mut();
        let stop = stops.entry(id.clone());
        stop.or_insert_with(|| cx.focus_handle().tab_stop(true))
            .clone()
    }

    /// The id of what has `focus` in the list.
    #[cfg(test)]
    pub(crate) fn stop_of(&self, focus: &FocusHandle) -> Option<String> {
        let stops = self.stops.borrow();
        let (id, _) = stops.iter().find(|(_, stop)| *stop == focus)?;
        Some(id.to_string())
    }

    /// A button of the list, which scrolls to it when Tab goes there.
    fn button(&self, id: impl Into<SharedString>, cx: &App) -> Button {
        let id = id.into();
        let (stop, selector) = (self.stop(&id, cx), id.clone());
        Button::new(id.clone())
            .debug_selector(move || selector.to_string())
            .accessibility_id(id)
            .track_focus(&stop)
            .child(self.follow(stop))
    }

    /// Laid over what has `focus`: brings it into view when it gets the keys.
    fn follow(&self, focus: FocusHandle) -> impl IntoElement + use<> {
        let (followed, scroll) = (self.followed.clone(), self.facts.scroll.clone());
        let pressed = self.pressed.clone();
        gpui::canvas(
            move |bounds, window, cx| {
                let mut followed = followed.borrow_mut();
                let before = followed.as_ref() == Some(&focus);
                if !focus.contains_focused(window, cx) {
                    followed.take_if(|_| before);
                    return;
                }
                if before {
                    return;
                }
                *followed = Some(focus);
                // The list must not move under a press.
                if let Some(scroll) = scroll.filter(|_| !pressed.get()) {
                    // A button's border is around what is laid over it.
                    scroll_to(&scroll, bounds.dilate(px(1.)), window, cx);
                }
            },
            |_, (), _, _| {},
        )
        .absolute()
        .inset_0()
    }

    /// The note was sent, and no agent of now can read it (#782).
    fn unread(&self, note: &Note) -> bool {
        note.status == NoteStatus::Open && note.unreached && !self.facts.joined
    }

    /// The window supplies these when laying out the panel and toolbar.
    pub(crate) fn set_facts(&mut self, facts: NotesFacts) {
        if self.facts.shown != facts.shown {
            self.link_choice = None;
            self.group_error = None;
        }
        self.facts = facts;
    }

    fn hinted(
        &self,
        id: impl Into<ElementId>,
        text: impl Into<SharedString>,
        child: impl IntoElement,
    ) -> Stateful<Div> {
        let (hint, text) = (self.hint, text.into());
        div()
            .id(id)
            .flex_shrink_0()
            .tooltip(move |window, cx| hint(&text, window, cx))
            .child(child)
    }

    fn act(&self, action: NotesAction, cx: &mut Context<Self>) {
        cx.emit(NotesEvent::Act(action));
    }

    /// Only a dispatched action makes the editor wait for the service.
    pub(crate) fn edit_dispatched(&mut self, sent: bool, cx: &mut Context<Self>) {
        if sent && let Some(edit) = &mut self.edit {
            edit.pending = true;
            edit.error = None;
            edit.input
                .editor
                .update(cx, |input, cx| input.set_readonly(true, cx));
            cx.notify();
        }
    }

    pub(crate) fn replying_to(&self) -> Option<&Note> {
        let edit = self.edit.as_ref()?;
        self.edited_note()
            .filter(|_| edit.kind == EditorKind::Reply)
    }

    fn repick_blocked(&self, note: &Note) -> Option<&'static str> {
        let Some(tab) = self.facts.shown.as_ref().filter(|tab| tab.0 == note.tab) else {
            return Some("Show the note's tab to pick again");
        };
        self.facts.repick_blocked.or_else(|| {
            self.frame
                .notes()
                .picker(tab)
                .is_some()
                .then_some("Finish what you are doing on the page first")
        })
    }

    pub(crate) fn pick_again(&self, cx: &mut Context<Self>) {
        let Some(note) = self.replying_to().filter(|_| self.facts.can_act) else {
            return;
        };
        if self.edit.as_ref().is_some_and(|edit| edit.pending)
            || self.repick_blocked(note).is_some()
        {
            return;
        }
        self.act(
            NotesAction::PickAgain {
                note: note.note.clone(),
                tab: Tab(note.tab.clone()),
            },
            cx,
        );
    }

    /// Nobody will answer the edit that was dispatched: it can be sent again.
    pub(crate) fn release_edit(&mut self, error: String, cx: &mut Context<Self>) {
        if self.edit.as_ref().is_some_and(|edit| edit.pending) {
            self.finish_edit(Some(error), cx);
        }
    }

    fn edited_note(&self) -> Option<&Note> {
        let edit = self.edit.as_ref()?;
        let mut notes = self.frame.notes().items().iter();
        notes.find(|note| note.note == edit.note)
    }

    /// What the person wrote in the panel and has not sent or saved.
    pub(crate) fn unsent(&self, cx: &App) -> Option<SharedString> {
        self.unsent_edit(cx).map(|unsent| unsent.text)
    }

    /// The same, with what it was for.
    pub(crate) fn unsent_edit(&self, cx: &App) -> Option<Unsent> {
        let (edit, note) = (self.edit.as_ref()?, self.edited_note()?);
        let text = edit.input.editor.read(cx).value();
        let reply = edit.kind == EditorKind::Reply;
        let saved = !reply && note.text == *text && edit.error.is_none();
        (!text.trim().is_empty() && !saved).then(|| Unsent {
            page: note.url.clone(),
            text,
            reply,
            pending: edit.pending,
        })
    }

    /// After a pick, give the reply's field the keys back when laying out the page.
    pub(crate) fn take_reply_focus(&mut self, cx: &App) -> Option<FocusHandle> {
        std::mem::take(&mut self.refocus).then(|| self.edit_focus(cx))?
    }

    /// The field of the open edit or reply.
    pub(crate) fn edit_focus(&self, cx: &App) -> Option<FocusHandle> {
        Some(self.edit.as_ref()?.input.editor.focus_handle(cx))
    }

    /// Opens the group of the other tabs if the edit is in it.
    fn open_edit_group(&mut self, shown: Option<&Tab>) {
        let (_, others) = self.frame.notes().split(shown);
        let edit = self.edit.as_ref();
        self.others |= edit.is_some_and(|edit| others.iter().any(|note| note.note == edit.note));
    }

    /// Brings the field of the edit into view.
    pub(crate) fn reveal_edit(&mut self, cx: &mut Context<Self>) {
        let shown = self.shown_tab().map(|entry| entry.tab.clone());
        self.open_edit_group(shown.as_ref());
        self.reveal.set(true);
        cx.notify();
    }

    /// Laid over what is `wanted` in view: brings it there once. If it has the
    /// keys, [`Self::follow`] over it has nothing left to do.
    fn bring(&self, wanted: &Rc<Cell<bool>>) -> impl IntoElement + use<> {
        let (wanted, scroll) = (wanted.clone(), self.facts.scroll.clone());
        let followed = self.followed.clone();
        gpui::canvas(
            move |bounds, window, cx| {
                if let Some(scroll) = scroll.filter(|_| wanted.take()) {
                    *followed.borrow_mut() = window.focused(cx);
                    scroll_to(&scroll, bounds, window, cx);
                }
            },
            |_, (), _, _| {},
        )
        .absolute()
        .size_full()
    }

    /// `field`, which [`Self::reveal_edit`] scrolls to.
    fn revealed(&self, field: Textarea, focus: FocusHandle) -> impl IntoElement {
        leaves_on_tab(div())
            .debug_selector(|| "note-field".into())
            .relative()
            .child(self.bring(&self.reveal))
            .child(self.follow(focus))
            .child(field)
    }

    /// The button that opens the editor on show, which gets the keys back.
    pub(crate) fn edit_button(&self, cx: &App) -> Option<FocusHandle> {
        let note = self.edited_note()?;
        let kind = match editable_revision(note) {
            Some(_) => "edit",
            None => "reply",
        };
        Some(self.stop(&format!("note-{kind}-{}", note.note).into(), cx))
    }

    /// Escape in the editor ends a reply's pick, or closes the editor unless
    /// words would be lost.
    fn escape_edit(&mut self, cx: &mut Context<Self>) {
        let (Some(edit), Some(note)) = (&self.edit, self.edited_note()) else {
            return;
        };
        cx.stop_propagation();
        let repick = self.frame.notes().repick(&edit.note);
        if repick.is_some_and(|repick| repick.picking) {
            self.act(NotesAction::Discard(Tab(note.tab.clone())), cx);
            return;
        }
        if edit.pending {
            return;
        }
        if self.unsent(cx).is_some() {
            if let Some(edit) = &mut self.edit {
                edit.kept = true;
            }
            self.reveal_kept.set(true);
            cx.notify();
            return;
        }
        self.cancel_note_edit(true, cx);
    }

    /// Around an editor: Escape in its field and on its buttons.
    fn escapes(&self, cx: &mut Context<Self>) -> Div {
        div()
            .capture_action(cx.listener(|view, _: &Escape, _, cx| view.escape_edit(cx)))
            .on_key_down(cx.listener(|view, event: &gpui::KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape" {
                    view.escape_edit(cx);
                }
            }))
    }

    /// What Escape says of words that are not saved. A reply to a note that
    /// changed meanwhile has no Send. It is above the field, where the
    /// smallest window has room for it and the first line of the words.
    fn kept_words(
        &self,
        edit: &NoteEdit,
        changed: bool,
        cx: &App,
    ) -> Option<impl IntoElement + use<>> {
        let text = match edit.kind {
            EditorKind::Edit => "Not saved yet. Press Tab for Save and Cancel.",
            EditorKind::Reply if changed => "Not sent yet. Press Tab for New note and Cancel.",
            EditorKind::Reply => "Not sent yet. Press Tab for Send and Cancel.",
        };
        edit.kept.then(|| {
            div()
                .debug_selector(|| "note-kept".into())
                .relative()
                .child(self.bring(&self.reveal_kept))
                .text_sm()
                .whitespace_normal()
                .text_color(cx.theme().muted_foreground)
                .child(text)
        })
    }

    pub(crate) fn finish_edit(&mut self, error: Option<String>, cx: &mut Context<Self>) {
        if let Some(error) = error {
            if let Some(edit) = &mut self.edit {
                edit.pending = false;
                edit.error = Some(error);
                edit.input
                    .editor
                    .update(cx, |input, cx| input.set_readonly(false, cx));
            }
        } else {
            self.edit = None;
        }
        cx.notify();
    }

    /// Keep the editor and cached captures in step with the service's frame.
    pub(crate) fn set_frame(&mut self, next: &Frame, cx: &mut Context<Self>) {
        let previous = &self.frame;
        // A replaced browser context retires its notes. An invisible editor
        // must not prevent starting a new edit in the replacement context.
        if let Some(edit) = &mut self.edit {
            if let Some(note) = next
                .notes()
                .items()
                .iter()
                .find(|note| note.note == edit.note)
            {
                // A group save can update this note even when another is refused.
                // Its frame can arrive before or after the error.
                if edit.kind == EditorKind::Edit
                    && (edit.pending || edit.error.is_some())
                    && let Some(revision) = editable_revision(note)
                    && note.text == edit.input.editor.read(cx).value().trim()
                {
                    edit.revision = revision;
                }
            } else {
                self.edit = None;
            }
        }
        self.images.retain(|id, image| {
            next.notes()
                .capture(id)
                .is_some_and(|current| Arc::ptr_eq(&image.png, current))
        });
        self.pinned.retain(|id, image| {
            next.notes()
                .pinned_capture(id)
                .is_some_and(|current| Arc::ptr_eq(&image.png, current))
        });
        self.round_images.retain(|(id, round), image| {
            next.notes()
                .archived_capture(id, *round)
                .is_some_and(|png| Arc::ptr_eq(&image.png, png))
        });
        let picks: Vec<_> = next.notes().picks().collect();
        self.picked
            .retain(|(id, pick), _| picks.contains(&(id, *pick)));
        for (id, pick) in picks {
            if let Some(png) = next.notes().picked_capture(id, pick) {
                self.picked
                    .entry((id.clone(), pick))
                    .or_insert_with(|| AnswerImage::new(png));
            }
        }
        let picking = |frame: &Frame| {
            let edit = self.edit.as_ref()?;
            Some(frame.notes().repick(&edit.note)?.picking)
        };
        self.refocus |= picking(previous) == Some(true) && picking(next) == Some(false);
        let listed = |id: &String| next.notes().items().iter().any(|note| &note.note == id);
        self.history_open.retain(listed);
        for note in next.notes().items() {
            if let Some(png) = next.notes().pinned_capture(&note.note) {
                self.pinned
                    .entry(note.note.clone())
                    .or_insert_with(|| AnswerImage::new(png));
            }
            if let Some(png) = next.notes().capture(&note.note) {
                self.images
                    .entry(note.note.clone())
                    .or_insert_with(|| AnswerImage::new(png));
            }
            for round in &note.history {
                if let Some(png) = next.notes().archived_capture(&note.note, round.round) {
                    self.round_images
                        .entry((note.note.clone(), round.round))
                        .or_insert_with(|| AnswerImage::new(png));
                }
            }
        }
        let tab = |frame: &Frame| frame.active().map(|entry| entry.tab.clone());
        let left = tab(previous) != tab(next);
        self.frame = next.clone();
        if left {
            self.open_edit_group(tab(next).as_ref());
            self.link_choice = None;
            self.group_error = None;
        }
        if self.picking() {
            self.link_choice = None;
        }
        self.prune_link_choice();
        cx.notify();
    }

    /// The tab the notes are about. A watched tab that closed is not the one
    /// they moved on to.
    fn shown_tab(&self) -> Option<&TabRow> {
        let active = self.frame.active();
        active.filter(|entry| self.facts.shown.as_ref() == Some(&entry.tab))
    }

    fn panel(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let notes = self.frame.notes();
        let active = self.shown_tab().map(|entry| {
            let title = if entry.title.is_empty() {
                entry.url.clone()
            } else {
                entry.title.clone()
            };
            (entry.tab.clone(), title)
        });
        let (on_tab, others) = notes.split(active.as_ref().map(|(tab, _)| tab));
        let handover = Handover::of(self, active.as_ref().map(|(tab, _)| tab), &on_tab);
        let theme = cx.theme().clone();
        div()
            .id("notes-panel")
            .map(|panel| match self.facts.fills {
                true => panel.size_full(),
                false => panel
                    .w(theme::ui(320.))
                    .max_w(gpui::relative(0.42))
                    .flex_shrink_0(),
            })
            .flex()
            .flex_col()
            .border_l_1()
            .border_color(theme.border)
            .when_some(self.link_focus.as_ref(), |panel, focus| {
                match self.link_choice {
                    Some(_) => panel.track_focus(focus).tab_group(),
                    // Without size, so that no click in the panel takes the
                    // keys from a pick on the page.
                    None => panel.child(div().size_0().track_focus(focus)),
                }
            })
            .when(self.link_choice.is_some(), |panel| {
                panel.on_key_down(cx.listener(|view, event: &gpui::KeyDownEvent, _, cx| {
                    if event.keystroke.key == "escape" && view.cancel_link(cx) {
                        cx.stop_propagation();
                    }
                }))
            })
            .map(|panel| {
                if let Some(choice) = &self.link_choice {
                    panel.child(self.link_bar(choice, cx))
                } else {
                    panel.child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap_2()
                            .justify_between()
                            .items_center()
                            .p_3()
                            .border_b_1()
                            .border_color(theme.border)
                            .child(div().font_semibold().child("Notes"))
                            .child(self.send_buttons(handover, cx)),
                    )
                }
            })
            .when_some(
                self.group_error.as_deref().or(notes.unavailable()),
                |panel, error| {
                    panel.child(
                        wrapping_label()
                            .id("notes-group-error")
                            .role(gpui::Role::Label)
                            .aria_label(error.to_owned())
                            .debug_selector(|| "notes-group-error".into())
                            .px_3()
                            .py_2()
                            .text_sm()
                            .text_color(theme.danger)
                            .child(error.to_owned()),
                    )
                },
            )
            .child(
                div()
                    .id("notes-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .when_some(self.facts.scroll.as_ref(), |list, scroll| {
                        list.track_scroll(scroll)
                    })
                    .capture_any_mouse_down(cx.listener(
                        |view, press: &gpui::MouseDownEvent, _, _| {
                            if press.button == gpui::MouseButton::Left {
                                view.pressed.set(true);
                            }
                        },
                    ))
                    .capture_any_mouse_up(cx.listener(|view, press: &gpui::MouseUpEvent, _, _| {
                        if press.button == gpui::MouseButton::Left {
                            view.pressed.set(false);
                        }
                    }))
                    .on_mouse_up_out(
                        gpui::MouseButton::Left,
                        cx.listener(|view, _, _, _| view.pressed.set(false)),
                    )
                    .p_3()
                    .flex()
                    .flex_col()
                    .when_else(
                        self.link_choice.is_some(),
                        |list| list.gap_2(),
                        |list| list.gap_3(),
                    )
                    .when_some(
                        active
                            .map(|(_, title)| title)
                            .filter(|_| self.link_choice.is_none()),
                        |list, title| {
                            list.child(
                                div()
                                    .text_xs()
                                    .font_semibold()
                                    .text_color(theme.muted_foreground)
                                    .truncate()
                                    // Else a list that scrolls takes its height.
                                    .flex_shrink_0()
                                    .debug_selector(|| "notes-page-title".into())
                                    .child(title),
                            )
                        },
                    )
                    .when(on_tab.is_empty() && self.link_choice.is_none(), |list| {
                        list.child(
                            div()
                                .text_sm()
                                .text_color(theme.muted_foreground)
                                .child("Use Annotate to leave a note."),
                        )
                    })
                    .children(self.note_cards(on_tab, cx))
                    // None of them can join a link.
                    .when(!others.is_empty() && self.link_choice.is_none(), |list| {
                        list.child(self.other_tabs_header(others.len(), cx))
                            .when(self.others, |list| {
                                list.children(self.note_cards(others, cx))
                            })
                    }),
            )
    }

    /// The button that hands the tab's notes to an agent, and the menu with
    /// both ways to do it.
    fn send_buttons(&self, handover: Handover, cx: &mut Context<Self>) -> impl IntoElement {
        let main = handover.main();
        let (label, enabled) = handover.item(main);
        let menu = handover.clone();
        let arrow = Rc::new(Cell::new(Bounds::default()));
        let painted = arrow.clone();
        div()
            .flex()
            .max_w_full()
            .gap_1()
            .child(
                Button::new("send-notes")
                    .flex_shrink(1.)
                    .min_w_0()
                    .overflow_hidden()
                    .accessibility_id("send-notes")
                    .debug_selector(|| "send-notes".into())
                    .small()
                    .label(label)
                    .disabled(!enabled)
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(NotesEvent::Handover(handover.target.clone(), main));
                    })),
            )
            .children(self.facts.send_menu.then(|| {
                div()
                    .relative()
                    .flex_shrink_0()
                    .child(
                        gpui::canvas(move |bounds, _, _| painted.set(bounds), |_, _, _, _| {})
                            .absolute()
                            .size_full(),
                    )
                    .child(
                        Button::new("send-notes-menu")
                            .accessibility_id("send-notes-menu")
                            .debug_selector(|| "send-notes-menu".into())
                            .small()
                            .icon(IconName::ChevronDown)
                            .accessibility_label("More ways to send notes")
                            .disabled(!HandoverWay::ALL.iter().any(|way| menu.item(*way).1))
                            .on_click(cx.listener(move |_, _, _, cx| {
                                cx.emit(NotesEvent::SendMenu {
                                    target: menu.target.clone(),
                                    at: arrow.get().bottom_right(),
                                    items: HandoverWay::ALL.map(|way| menu.item(way)),
                                });
                            })),
                    )
            }))
    }

    fn other_tabs_header(&self, count: usize, cx: &mut Context<Self>) -> impl IntoElement {
        let open = self.others;
        let label = format!("Other tabs ({count})");
        let stop = self.stop(&"notes-other-tabs".into(), cx);
        div()
            .id("notes-other-tabs")
            .debug_selector(|| "notes-other-tabs".into())
            .role(gpui::Role::Button)
            .aria_label(label.clone())
            .aria_expanded(open)
            .track_focus(&stop)
            // As with the other buttons, a press leaves the keys where they are.
            .on_mouse_down(gpui::MouseButton::Left, |_, window, _| {
                window.prevent_default();
            })
            .focus(marked(cx.theme().ring))
            .relative()
            .child(self.follow(stop))
            .flex()
            .items_center()
            .gap_1()
            .pt_2()
            .border_t_1()
            .border_color(cx.theme().border)
            .text_xs()
            .font_semibold()
            .text_color(cx.theme().muted_foreground)
            .child(if open {
                IconName::ChevronDown
            } else {
                IconName::ChevronRight
            })
            .child(label)
            .cursor_pointer()
            .on_click(cx.listener(|view, _, _, cx| {
                view.others = !view.others;
                cx.notify();
            }))
    }

    fn begin_note_edit(
        &mut self,
        id: &str,
        kind: EditorKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.edit.is_some() || !self.facts.can_act {
            return;
        }
        let Some(note) = self
            .frame
            .notes()
            .items()
            .iter()
            .find(|note| note.note == id)
        else {
            return;
        };
        let Some(revision) = kind.revision(note) else {
            return;
        };
        let editor = match kind {
            EditorKind::Edit => {
                let text = note.text.clone();
                let end = text.len();
                cx.new(|cx| {
                    let mut editor = TextareaState::new(window, cx).default_value(text);
                    editor.set_selected_range(end..end, cx);
                    editor
                })
            }
            EditorKind::Reply => {
                cx.new(|cx| TextareaState::new(window, cx).placeholder("Write a reply…"))
            }
        };
        let events = cx.subscribe(&editor, |view, _, event, cx| match event {
            InputEvent::Change => {
                if let Some(edit) = &mut view.edit
                    && std::mem::take(&mut edit.kept)
                {
                    // What it said can have moved the field out of view.
                    view.reveal.set(true);
                }
                cx.notify();
            }
            InputEvent::PressEnter {
                secondary: true, ..
            } => view.confirm_note_edit(cx),
            _ => {}
        });
        let field = editor.focus_handle(cx);
        self.edit = Some(NoteEdit {
            note: id.to_owned(),
            revision,
            kind,
            input: Composer {
                editor,
                _events: events,
            },
            pending: false,
            error: None,
            kept: false,
        });
        cx.emit(NotesEvent::FocusField(field));
        cx.notify();
    }

    /// The window can send what is in the editor.
    fn can_submit(&self, edit: &NoteEdit, cx: &App) -> bool {
        let repick = self.frame.notes().repick(&edit.note);
        self.facts.can_act
            && !edit.pending
            // Sent now, a reply would go without what is being picked.
            && !repick.is_some_and(|repick| repick.picking)
            && !edit.input.editor.read(cx).value().trim().is_empty()
    }

    /// The reply's pick is on another page than its note.
    fn picked_elsewhere(&self, note: &Note) -> bool {
        let repick = self.frame.notes().repick(&note.note);
        repick
            .and_then(|repick| repick.picked.as_ref())
            .is_some_and(|picked| !clast_browser_sdk::same_page(&picked.url, &note.url))
    }

    /// Does what the editor's first button does, if it can be used now.
    fn confirm_note_edit(&mut self, cx: &mut Context<Self>) {
        let (Some(edit), Some(note)) = (&self.edit, self.edited_note()) else {
            return;
        };
        let changed = edit.kind.revision(note) != Some(edit.revision);
        let ready = match edit.kind {
            EditorKind::Edit => note.request_revision.is_some(),
            EditorKind::Reply => changed || !self.picked_elsewhere(note),
        };
        if ready && self.can_submit(edit, cx) {
            self.submit_note_edit(changed, false, cx);
        }
    }

    /// The editable members with the words of `note`, which one edit can change.
    fn group_edits(&self, note: &Note) -> Vec<(String, u64)> {
        let members = self.frame.notes().group_members(note);
        members
            .filter(|member| member.text == note.text)
            .filter_map(|member| Some((member.note.clone(), editable_revision(member)?)))
            .collect()
    }

    fn submit_note_edit(&mut self, follow_up: bool, only_one: bool, cx: &mut Context<Self>) {
        let Some(edit) = self.edit.as_ref().filter(|edit| !edit.pending) else {
            return;
        };
        let text = edit.input.editor.read(cx).value().trim().to_owned();
        let repick = self.frame.notes().repick(&edit.note);
        if text.is_empty() || repick.is_some_and(|repick| repick.picking) {
            return;
        }
        let pick = repick.and_then(|repick| Some(repick.picked.as_ref()?.pick));
        let action = match (follow_up, edit.kind) {
            (true, _) => NotesAction::FollowUp {
                note: edit.note.clone(),
                text,
                pick,
            },
            (false, EditorKind::Edit) => {
                if !only_one
                    && let Some(note) = self.edited_note()
                    && editable_revision(note) == Some(edit.revision)
                {
                    let members = self.group_edits(note);
                    if members.len() > 1 {
                        self.act(NotesAction::EditGroup { members, text }, cx);
                        return;
                    }
                }
                NotesAction::Edit {
                    note: edit.note.clone(),
                    request_revision: edit.revision,
                    text,
                }
            }
            (false, EditorKind::Reply) => NotesAction::Reply {
                note: edit.note.clone(),
                request_revision: edit.revision,
                text,
                pick,
            },
        };
        self.act(action, cx);
    }

    fn reply_editor(
        &self,
        note: &Note,
        edit: &NoteEdit,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let stale = EditorKind::Reply.revision(note) != Some(edit.revision);
        let disabled = !self.can_submit(edit, cx);
        let elsewhere = self.picked_elsewhere(note);
        self.escapes(cx)
            .flex()
            .flex_col()
            .gap_2()
            .children(self.kept_words(edit, stale, cx))
            .child(
                self.revealed(
                    Textarea::new(&edit.input.editor)
                        .accessibility_id("note-reply-text")
                        .aria_label("Reply text")
                        .readonly(edit.pending)
                        .h(theme::ui(76.))
                        .w_full(),
                    edit.input.editor.focus_handle(cx),
                ),
            )
            .child(self.reply_pick(note, edit.pending, cx))
            .when(elsewhere, |editor| {
                editor.child(
                    div()
                        .text_xs()
                        .whitespace_normal()
                        .text_color(cx.theme().muted_foreground)
                        .child("This pick is on another page than the note. Save it as a new note, or pick on the note's page."),
                )
            })
            .when_some(
                edit.error
                    .clone()
                    .or_else(|| stale.then(|| "This note changed while you were writing.".into())),
                |editor, error| {
                    editor.child(div().text_sm().text_color(cx.theme().danger).child(error))
                },
            )
            .child(
                div()
                    .flex()
                    .gap_2()
                    .when(!stale, |row| {
                        row.child(
                            self.button("note-reply-send", cx)
                                .small()
                                .primary()
                                .label("Send")
                                .disabled(disabled || elsewhere)
                                .on_click(cx.listener(|view, _, _, cx| {
                                    view.submit_note_edit(false, false, cx);
                                })),
                        )
                    })
                    .child(self.hinted(
                        "note-reply-new-hint",
                        "Save the reply as a linked private draft",
                        self.button("note-reply-new", cx)
                            .small()
                            .outline()
                            .label("New note")
                            .disabled(disabled)
                            .on_click(cx.listener(|view, _, _, cx| {
                                view.submit_note_edit(true, false, cx);
                            })),
                    ))
                    .child(
                        self.button("note-reply-cancel", cx)
                            .small()
                            .ghost()
                            .label("Cancel")
                            .disabled(edit.pending)
                            .on_click(cx.listener(|view, event: &gpui::ClickEvent, _, cx| {
                                view.cancel_note_edit(event.is_keyboard(), cx);
                            })),
                    ),
            )
    }

    /// The element picked again for the reply, and the way to pick one.
    fn reply_pick(
        &self,
        note: &Note,
        pending: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let theme = cx.theme().clone();
        let id = note.note.clone();
        let repick = self.frame.notes().repick(&id);
        let picking = repick.is_some_and(|repick| repick.picking);
        let picked = repick.and_then(|repick| repick.picked.as_ref());
        let error = repick.and_then(|repick| repick.error.clone());
        let missed = repick.is_some_and(|repick| repick.missed);
        let next = match picked {
            Some(_) => "Your earlier pick stays.",
            None => "Pick again, or send the reply without it.",
        };
        let blocked = self.repick_blocked(note).filter(|_| !picking);
        let [tooltip, advice] = pick_hints(self.pick_keys);
        let tab = Tab(note.tab.clone());
        let say = |color, text: SharedString| {
            div()
                .text_xs()
                .whitespace_normal()
                .text_color(color)
                .child(text)
        };
        div()
            .flex()
            .flex_col()
            .gap_2()
            .when_some(picked, |area, picked| {
                let image = self.picked.get(&(id.clone(), picked.pick));
                let target = CaptureTarget::Pick {
                    pick: picked.pick,
                    round: None,
                };
                area.child(
                    div()
                        .flex()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(self.thumbnail(
                            "New pick",
                            image.ok_or("Capture unavailable"),
                            96.,
                            &id,
                            target,
                            cx,
                        )),
                )
            })
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(
                        self.hinted(
                            "note-pick-again-hint",
                            blocked.map_or(tooltip, SharedString::from),
                            self.button("note-pick-again", cx)
                                .small()
                                .outline()
                                .icon(IconName::SquareMousePointer)
                                .label(if picking { "Cancel pick" } else { "Pick again" })
                                .disabled(!self.facts.can_act || pending || blocked.is_some())
                                .on_click(cx.listener(move |view, _, _, cx| {
                                    if picking {
                                        let stop = NotesAction::Discard(tab.clone());
                                        view.act(stop, cx);
                                    } else {
                                        view.pick_again(cx);
                                    }
                                })),
                        ),
                    )
                    .when(picked.is_some() && !picking, |row| {
                        row.child(
                            self.button("note-pick-remove", cx)
                                .small()
                                .ghost()
                                .label("Remove pick")
                                .disabled(!self.facts.can_act || pending)
                                .on_click(cx.listener(|view, _, _, cx| {
                                    view.act(NotesAction::DropPick, cx);
                                })),
                        )
                    }),
            )
            .map(|area| match error {
                _ if picking => area.child(say(
                    theme.muted_foreground,
                    "Click an element on the page. Escape cancels.".into(),
                )),
                Some(error) => area.child(say(theme.danger, format!("{error} {next}").into())),
                None if missed => area.child(say(
                    theme.muted_foreground,
                    format!("Nothing was picked. {next}").into(),
                )),
                None if picked.is_none() => area.child(say(theme.muted_foreground, advice)),
                None => area,
            })
    }

    /// `by_keys`, the button that opened the editor gets the keys back.
    fn cancel_note_edit(&mut self, by_keys: bool, cx: &mut Context<Self>) {
        let edit = self.edit.as_ref().filter(|edit| !edit.pending);
        if let Some(edit) = edit {
            if let Some(back) = self.edit_button(cx).filter(|_| by_keys) {
                cx.emit(NotesEvent::FocusField(back));
            }
            // Also for a pick this window has not heard of yet.
            if edit.kind == EditorKind::Reply {
                self.act(NotesAction::DropPick, cx);
            }
            self.edit = None;
            cx.notify();
        }
    }

    fn note_editor(
        &self,
        note: &Note,
        edit: &NoteEdit,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let follow_up = editable_revision(note) != Some(edit.revision);
        let explanation = edit_lock_reason(note).unwrap_or(match note.status {
            NoteStatus::Acknowledged | NoteStatus::Answered | NoteStatus::Resolved => {
                "An agent picked up this note. You can keep your changes in a private follow-up."
            }
            _ => "This note changed while you were editing. You can keep your changes in a private follow-up.",
        });
        let disabled = !self.can_submit(edit, cx) || note.request_revision.is_none();
        let alike = if follow_up {
            0
        } else {
            self.group_edits(note).len()
        };
        let members = self.frame.notes().group_members(note);
        let editable = members.filter(|m| editable_revision(m).is_some()).count();
        self.escapes(cx)
            .flex()
            .flex_col()
            .gap_2()
            .when(follow_up, |editor| {
                editor.child(
                    div()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child(explanation),
                )
            })
            .children(self.kept_words(edit, follow_up, cx))
            .child(
                self.revealed(
                    Textarea::new(&edit.input.editor)
                        .accessibility_id("note-edit-text")
                        .aria_label("Edited note text")
                        .readonly(edit.pending)
                        .h(theme::ui(76.))
                        .w_full(),
                    edit.input.editor.focus_handle(cx),
                ),
            )
            .when_some(edit.error.clone(), |editor, error| {
                editor.child(
                    div()
                        .debug_selector(|| "note-edit-error".into())
                        .text_sm()
                        .text_color(cx.theme().danger)
                        .child(error),
                )
            })
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .child(
                        self.button(
                            if follow_up {
                                "note-follow-up"
                            } else {
                                "note-save"
                            },
                            cx,
                        )
                        .small()
                        .primary()
                        .label(if edit.pending {
                            "Saving…".to_owned()
                        } else if follow_up {
                            "Save as draft".to_owned()
                        } else if alike > 1 && alike == editable {
                            format!("Save for all {alike}")
                        } else if alike > 1 {
                            format!("Save for {alike} of {editable}")
                        } else {
                            "Save".to_owned()
                        })
                        .disabled(disabled)
                        .on_click(cx.listener(move |view, _, _, cx| {
                            view.submit_note_edit(follow_up, false, cx);
                        })),
                    )
                    .when(alike > 1, |row| {
                        row.child(
                            self.button("note-save-one", cx)
                                .small()
                                .outline()
                                .label(format!("Only {}", note.note))
                                .disabled(disabled)
                                .on_click(cx.listener(|view, _, _, cx| {
                                    view.submit_note_edit(false, true, cx);
                                })),
                        )
                    })
                    .child(
                        self.button("note-edit-cancel", cx)
                            .small()
                            .ghost()
                            .label("Cancel")
                            .disabled(edit.pending)
                            .on_click(cx.listener(|view, event: &gpui::ClickEvent, _, cx| {
                                view.cancel_note_edit(event.is_keyboard(), cx);
                            })),
                    ),
            )
    }

    fn note_history(&self, note: &Note, cx: &mut Context<Self>) -> impl IntoElement {
        let id = note.note.clone();
        let opened = self.history_open.contains(&id);
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                self.button(format!("note-history-{id}"), cx)
                    .small()
                    .ghost()
                    .selected(opened)
                    .label(if opened {
                        "Hide history"
                    } else {
                        "Show history"
                    })
                    .on_click(cx.listener(move |view, _, _, cx| {
                        cx.stop_propagation();
                        if opened {
                            view.history_open.remove(&id);
                        } else {
                            view.history_open.insert(id.clone());
                            view.act(NotesAction::LoadHistoryPicks(id.clone()), cx);
                        }
                        cx.notify();
                    })),
            )
            .when(opened, |history| {
                history.children(
                    note.history
                        .iter()
                        .map(|round| self.note_round(note, round, cx)),
                )
            })
    }

    fn note_round(&self, note: &Note, round: &NoteRound, cx: &mut Context<Self>) -> gpui::Div {
        let id = note.note.clone();
        let number = round.round;
        let capture = self.frame.notes().round_capture(&id, number);
        let image = self.round_images.get(&(id.clone(), number));
        let style = cx.theme().clone();
        div()
            .flex()
            .flex_col()
            .gap_1()
            .border_l_1()
            .border_color(style.border)
            .pl_2()
            .text_sm()
            .child(
                div()
                    .text_xs()
                    .font_semibold()
                    .text_color(style.muted_foreground)
                    .child(format!("Round {number} · {}", note_status(round.status))),
            )
            .child(div().whitespace_normal().child(round.text.clone()))
            .when_some(round.pick.as_ref(), |entry, pick| {
                entry.child(self.picked_thumbnail(&id, pick.pick, Some(number), 96., cx))
            })
            .when_some(round.answer.as_ref(), |entry, answer| {
                entry.child(
                    div()
                        .whitespace_normal()
                        .child(format!("Agent answer · {}", answer.text)),
                )
            })
            .when_some(image, |entry, image| {
                let label = if round
                    .answer
                    .as_ref()
                    .is_some_and(|answer| answer.element_missing)
                {
                    "Returned · viewport"
                } else {
                    "Returned"
                };
                entry.child(self.thumbnail(
                    label,
                    Ok(image),
                    96.,
                    &id,
                    CaptureTarget::Round(number),
                    cx,
                ))
            })
            .when(round.answer.is_some() && !round.screenshot, |entry| {
                entry.child(
                    div()
                        .text_xs()
                        .text_color(style.muted_foreground)
                        .child(ANSWER_TOO_LARGE),
                )
            })
            .when(
                matches!(capture, Some(RoundCapture::Unavailable)),
                |entry| {
                    entry.child(
                        div()
                            .text_xs()
                            .text_color(style.muted_foreground)
                            .child("Capture unavailable"),
                    )
                },
            )
            .when_some(
                round.answer.as_ref().and_then(viewport_explanation),
                |entry, explanation| {
                    entry.child(
                        div()
                            .text_xs()
                            .text_color(style.muted_foreground)
                            .child(explanation),
                    )
                },
            )
            .when(round.screenshot && image.is_none(), |entry| {
                let loading = matches!(capture, Some(RoundCapture::Loading));
                entry.child(
                    self.button(format!("note-round-load-{id}-{number}"), cx)
                        .small()
                        .outline()
                        .label(if loading {
                            "Loading capture…"
                        } else {
                            "Load capture"
                        })
                        .disabled(loading || !self.facts.can_act)
                        .on_click(cx.listener(move |view, _, _, cx| {
                            cx.stop_propagation();
                            let action = NotesAction::LoadRoundCapture {
                                note: id.clone(),
                                round: number,
                            };
                            view.act(action, cx);
                        })),
                )
            })
    }

    /// What a sent request was about, when its writer picked again for it.
    fn picked_thumbnail(
        &self,
        id: &str,
        pick: u64,
        round: Option<u64>,
        height: f32,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let loading = self.frame.notes().loading_images;
        let image = self.picked.get(&(id.to_owned(), pick));
        self.thumbnail(
            "Picked again",
            image.ok_or(capture_placeholder(true, loading, "Capture unavailable")),
            height,
            id,
            CaptureTarget::Pick { pick, round },
            cx,
        )
        .into_any_element()
    }

    fn reviewed_note_actions(&self, note: &Note, cx: &mut Context<Self>) -> impl IntoElement {
        let id = note.note.clone();
        let reply_id = id.clone();
        let resolved = note.status == NoteStatus::Resolved;
        div()
            .flex()
            .gap_2()
            .child(
                self.button(format!("note-status-{id}"), cx)
                    .small()
                    .outline()
                    .flex_1()
                    .label(if resolved { "Reopen" } else { "Resolve" })
                    .disabled(
                        !self.facts.can_act
                            || self
                                .edit
                                .as_ref()
                                .is_some_and(|edit| edit.note == id && edit.pending),
                    )
                    .on_click(cx.listener(move |view, _, _, cx| {
                        cx.stop_propagation();
                        let action = if resolved {
                            NotesAction::Reopen(id.clone())
                        } else {
                            NotesAction::Resolve(id.clone())
                        };
                        view.act(action, cx);
                    })),
            )
            .when(EditorKind::Reply.revision(note).is_some(), |row| {
                row.child(
                    self.button(format!("note-reply-{reply_id}"), cx)
                        .small()
                        .outline()
                        .flex_1()
                        .label("Reply")
                        .disabled(!self.facts.can_act || self.edit.is_some())
                        .on_click(cx.listener(move |view, _, window, cx| {
                            cx.stop_propagation();
                            view.begin_note_edit(&reply_id, EditorKind::Reply, window, cx);
                        })),
                )
            })
    }

    /// For a note the tab's agent does not have: it was sent to an earlier one.
    fn send_again(&self, note: &Note, cx: &mut Context<Self>) -> impl IntoElement {
        let id = note.note.clone();
        let button = SharedString::from(format!("note-send-again-{id}"));
        self.hinted(
            SharedString::from(format!("{button}-hint")),
            "To every agent that has this tab",
            self.button(button, cx)
                .small()
                .outline()
                .label("Send again")
                .disabled(!self.facts.can_act)
                .on_click(cx.listener(move |view, _, _, cx| {
                    cx.stop_propagation();
                    view.act(NotesAction::SendAgain(id.clone()), cx);
                })),
        )
    }

    fn note_cards(&self, notes: Vec<&Note>, cx: &mut Context<Self>) -> Vec<Stateful<Div>> {
        let mut groups = HashSet::new();
        let mut cards = Vec::new();
        let frame = self.frame.notes();
        for note in notes {
            if let Some(group) = &note.group {
                if !groups.insert((&note.tab, group)) {
                    continue;
                }
                let members: Vec<_> = frame.group_members(note).collect();
                if members.len() > 1 {
                    let shown = self
                        .edit
                        .as_ref()
                        .and_then(|edit| members.iter().find(|member| member.note == edit.note))
                        .or_else(|| {
                            let selected = frame.selected_member(group)?;
                            members.iter().find(|member| member.note == selected)
                        })
                        .copied()
                        .unwrap_or(note);
                    cards.push(self.note_card(shown, &members, cx));
                    continue;
                }
            }
            cards.push(self.note_card(note, &[], cx));
        }
        cards
    }

    fn group_pager(&self, shown: &Note, members: &[&Note], cx: &mut Context<Self>) -> Div {
        let count = members.len();
        let frame = &self.frame;
        let coverage = group_coverage(frame, members);
        let theme = cx.theme().clone();
        div()
            .flex()
            .flex_col()
            .gap_1()
            .pb_2()
            .border_b_1()
            .border_color(theme.border)
            .text_xs()
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_x_2()
                    .gap_y_1()
                    .child(div().font_semibold().child(format!("{count} notes")))
                    .child(
                        wrapping_label()
                            .id("note-coverage")
                            .accessibility_id("note-coverage")
                            .role(gpui::Role::Label)
                            .text_color(theme.muted_foreground)
                            .aria_label(coverage.clone())
                            .child(coverage),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_1()
                    .children(members.iter().map(|member| {
                        let (mark, state) = MemberState::of(frame, member).label();
                        let picture = if answered_without_picture(member) {
                            ", without a picture"
                        } else {
                            ""
                        };
                        let id = SharedString::from(format!("note-member-{}", member.note));
                        let selected = member.note == shown.note;
                        self.open_button(member, id, format!("{} {mark}", member.note), cx)
                            .outline()
                            .accessibility_label(format!("{}, {state}{picture}", member.note))
                            .selected(selected)
                            .toggled(selected)
                            .map(|button| {
                                if selected {
                                    button.border_1().border_color(theme::INFO).font_semibold()
                                } else {
                                    button.text_color(theme.muted_foreground)
                                }
                            })
                    })),
            )
    }

    fn open_button(
        &self,
        note: &Note,
        button: SharedString,
        label: String,
        cx: &mut Context<Self>,
    ) -> Button {
        let (id, tab) = (note.note.clone(), Tab(note.tab.clone()));
        self.button(button, cx)
            .label(label)
            .small()
            .disabled(self.edit.is_some() || !self.facts.can_act)
            .on_click(cx.listener(move |view, _, _, cx| {
                cx.stop_propagation();
                if !view.facts.stays_on_tab
                    && view.frame.tabs().iter().any(|entry| entry.tab == tab)
                    && view.frame.active().is_none_or(|active| active.tab != tab)
                {
                    cx.emit(NotesEvent::SelectTab(tab.clone()));
                }
                view.act(NotesAction::Open(Some(id.clone())), cx);
            }))
    }

    fn note_card(&self, note: &Note, members: &[&Note], cx: &mut Context<Self>) -> Stateful<Div> {
        if let Some(choice) = &self.link_choice {
            return self.link_card(note, members, choice, cx);
        }
        let unread = self.unread(note);
        let status = match unread {
            true => "No agent has this",
            false => note_status(note.status),
        };
        let theme = cx.theme().clone();
        let id = note.note.clone();
        let edit = self.edit.as_ref().filter(|edit| edit.note == id);
        let edit_id = id.clone();
        let request_edit = edit.filter(|edit| edit.kind == EditorKind::Edit);
        let opened = self.frame.notes().opened() == Some(id.as_str());
        let loading = self.frame.notes().loading_images;
        let carried_round = note.answer.as_ref().and_then(|answer| {
            answer
                .round
                .filter(|round| note.round.is_some_and(|current| *round != current))
        });
        let height = if opened { 180. } else { 96. };
        // On another page the element is not missing, only elsewhere (#950).
        let elsewhere = self.frame.note_elsewhere(note);
        let missing = !elsewhere && self.frame.notes().missing(note);
        let destination = self.frame.tabs().iter().find(|open| open.tab.0 == note.tab);
        let closed = destination.is_none();
        let title = destination.map_or("Tab closed", |entry| {
            if entry.title.is_empty() {
                &entry.url
            } else {
                &entry.title
            }
        });
        let open = (!opened).then(|| id.clone());
        let go_to = id.clone();
        // A watch stays on its tab.
        let shown = (self.facts.shown.as_ref()).is_some_and(|tab| tab.0 == note.tab);
        let reachable = !self.facts.stays_on_tab || shown;
        let tab = Tab(note.tab.clone());
        let also: Vec<_> = self.frame.notes().also_here(note).collect();
        let card = format!("note-card-{id}");
        let first = members.first().map_or(id.as_str(), |member| &member.note);
        div()
            .id(SharedString::from(format!("note-{first}")))
            .debug_selector(move || card.clone())
            .flex_shrink_0()
            .flex()
            .flex_col()
            .gap_2()
            .p_3()
            .border_1()
            .border_color(if opened {
                theme::INFO.into()
            } else {
                theme.border
            })
            .rounded_md()
            .when(edit.is_none(), |card| {
                // Opening a note shows its element; opening it again closes it.
                card.cursor_pointer()
                    .when(!opened, |card| card.hover(|card| card.bg(theme::SURFACE)))
                    .on_click(cx.listener(move |view, _, _, cx| {
                        // A watch stays on its tab.
                        if open.is_some()
                            && !closed
                            && !view.facts.stays_on_tab
                            && view.frame.active().is_none_or(|active| active.tab != tab)
                        {
                            cx.emit(NotesEvent::SelectTab(tab.clone()));
                        }
                        view.act(NotesAction::Open(open.clone()), cx);
                    }))
            })
            .when(!members.is_empty(), |card| {
                card.child(self.group_pager(note, members, cx))
            })
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_x_2()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    // Long states wrap, and the actions go below them when
                    // both do not fit.
                    .child(
                        div()
                            .flex_1()
                            .min_w(theme::ui(110.))
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap_x_2()
                            .child(
                                div()
                                    .font_semibold()
                                    .text_color(theme.foreground)
                                    .child(id.clone()),
                            )
                            .child(
                                wrapping_label()
                                    .debug_selector(|| format!("note-status-{id}"))
                                    .child(status),
                            )
                            .when_some(note.round.filter(|round| *round > 1), |row, round| {
                                row.child(wrapping_label().child(format!("Round {round}")))
                            })
                            .when(missing && !closed, |row| {
                                row.child(
                                    wrapping_label()
                                        .text_color(theme.danger)
                                        .child("Element missing"),
                                )
                            }),
                    )
                    .when(edit.is_none() && editable_revision(note).is_some(), |row| {
                        row.child(
                            self.button(format!("note-edit-{id}"), cx)
                                .small()
                                .ghost()
                                .flex_none()
                                .label("Edit")
                                .disabled(!self.facts.can_act || self.edit.is_some())
                                .on_click(cx.listener(move |view, _, window, cx| {
                                    cx.stop_propagation();
                                    view.begin_note_edit(&edit_id, EditorKind::Edit, window, cx);
                                })),
                        )
                    })
                    .children(self.group_actions(note, !members.is_empty(), cx)),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .truncate()
                    .child(format!("{} · {title}", note.tab)),
            )
            .when_some(note.linked_to.as_ref(), |card, previous| {
                card.child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(format!("Follow-up to {previous}")),
                )
            })
            .when(!also.is_empty(), |card| {
                card.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_1()
                        .text_xs()
                        .child(
                            div()
                                .id("note-shared-label")
                                .role(gpui::Role::Label)
                                .aria_label("Also on this element:")
                                .text_color(theme.muted_foreground)
                                .child("Also on this element:"),
                        )
                        .children(also.iter().filter_map(|id| {
                            let member = self
                                .frame
                                .notes()
                                .items()
                                .iter()
                                .find(|note| note.note == *id)?;
                            let button =
                                SharedString::from(format!("note-also-{}-{id}", note.note));
                            Some(
                                self.open_button(member, button, (*id).to_owned(), cx)
                                    .ghost(),
                            )
                        })),
                )
            })
            .when(!note.history.is_empty(), |card| {
                card.child(self.note_history(note, cx))
            })
            .when(
                request_edit.is_none_or(|edit| editable_revision(note) != Some(edit.revision)),
                |card| card.child(div().text_sm().whitespace_normal().child(note.text.clone())),
            )
            .when_some(request_edit, |card, edit| {
                card.child(self.note_editor(note, edit, cx))
            })
            .when_some(
                edit_lock_reason(note).filter(|_| edit.is_none()),
                |card, reason| {
                    card.child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(reason),
                    )
                },
            )
            .when(elsewhere, |card| {
                card.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(format!("Different page · {}", note.url)),
                        )
                        .child(
                            self.button(format!("note-go-{id}"), cx)
                                .small()
                                .outline()
                                .label("Go to page")
                                .disabled(!self.facts.can_act || !reachable)
                                .on_click(cx.listener(move |view, _, _, cx| {
                                    // The card around it opens the note on click.
                                    cx.stop_propagation();
                                    let action = NotesAction::GoToPage(go_to.clone());
                                    view.act(action, cx);
                                })),
                        ),
                )
            })
            .child(
                div()
                    .flex()
                    .gap_2()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .when(
                        opened || note.answer.as_ref().is_some_and(|a| a.element_missing),
                        |row| row.flex_col(),
                    )
                    .child(self.thumbnail(
                        "Original",
                        self.pinned.get(&id).ok_or(capture_placeholder(
                            note.screenshot,
                            loading,
                            "No picture when pinned.",
                        )),
                        height,
                        &id,
                        CaptureTarget::Pinned,
                        cx,
                    ))
                    .when_some(note.pick.as_ref(), |row, pick| {
                        row.child(self.picked_thumbnail(&id, pick.pick, None, height, cx))
                    })
                    .when_some(
                        note.answer.as_ref().filter(|answer| {
                            show_returned_slot(
                                carried_round,
                                answer.screenshot,
                                self.images.contains_key(&id),
                            )
                        }),
                        |row, answer| {
                            let label = if answer.element_missing {
                                "Returned · viewport"
                            } else {
                                "Returned"
                            };
                            row.child(self.thumbnail(
                                label,
                                self.images.get(&id).ok_or(capture_placeholder(
                                    answer.screenshot,
                                    loading,
                                    ANSWER_TOO_LARGE,
                                )),
                                height,
                                &id,
                                CaptureTarget::Answer,
                                cx,
                            ))
                        },
                    ),
            )
            .when_some(note.answer.as_ref(), |card, answer| {
                card.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .pt_2()
                        .border_t_1()
                        .border_color(theme.border)
                        .child(
                            div()
                                .text_xs()
                                .font_semibold()
                                .child(carried_round.map_or_else(
                                    || "Agent answer".to_owned(),
                                    |round| format!("Agent answer · Round {round}"),
                                )),
                        )
                        .child(
                            div()
                                .text_sm()
                                .whitespace_normal()
                                .child(answer.text.clone()),
                        )
                        .when_some(viewport_explanation(answer), |answer, explanation| {
                            answer.child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .debug_selector(move || explanation.into())
                                    .child(explanation),
                            )
                        }),
                )
            })
            .when(
                matches!(note.status, NoteStatus::Answered | NoteStatus::Resolved),
                |card| card.child(self.reviewed_note_actions(note, cx)),
            )
            // Without an agent, the panel's own button hands the note over.
            .when(
                unread && self.facts.agent && shown && edit.is_none(),
                |card| card.child(self.send_again(note, cx)),
            )
            .when_some(
                edit.filter(|edit| edit.kind == EditorKind::Reply),
                |card, edit| card.child(self.reply_editor(note, edit, cx)),
            )
    }

    /// `image`, or what to say in its place.
    fn thumbnail(
        &self,
        label: &'static str,
        image: Result<&AnswerImage, &'static str>,
        height: f32,
        id: &str,
        target: CaptureTarget,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let slot = div()
            .flex()
            .flex_col()
            .flex_grow(1.)
            .min_w_0()
            .gap_1()
            .child(label);
        let image = match image {
            Ok(image) => image,
            Err(placeholder) => {
                return slot
                    .child(
                        div()
                            .whitespace_normal()
                            .debug_selector(move || placeholder.into())
                            .child(placeholder),
                    )
                    .into_any_element();
            }
        };
        // The PNG's IHDR dimensions reserve space without decoding offscreen images.
        let ratio = match dimensions(&image.png) {
            Ok((width, height)) => width as f32 / height as f32,
            Err(message) => return slot.child(message).into_any_element(),
        };
        let image = image.image.clone();
        let selector = target.id(id);
        let focus = self.stop(&selector, cx);
        let id = id.to_owned();
        let key_id = id.clone();
        let slot = slot
            .id(selector.clone())
            .role(gpui::Role::Button)
            .accessibility_id(selector.clone())
            .aria_label(format!("View {label} capture"))
            .debug_selector(move || selector.to_string())
            .track_focus(&focus)
            .relative()
            .child(self.follow(focus))
            .cursor_pointer()
            .rounded_sm()
            .focus(marked(cx.theme().ring))
            .hover(|s| s.text_color(theme::FG))
            .on_key_down(cx.listener(move |view, key: &gpui::KeyDownEvent, _, cx| {
                if matches!(key.keystroke.key.as_str(), "enter" | "space") {
                    cx.stop_propagation();
                    view.open_capture(&key_id, target, cx);
                }
            }))
            .on_click(cx.listener(move |view, _, _, cx| {
                cx.stop_propagation();
                view.open_capture(&id, target, cx);
            }));
        // GPUI starts decoding in img's layout pass. Only lay out visible thumbnails.
        slot.child(
            gpui::canvas(
                move |bounds, window, cx| {
                    if !window.content_mask().bounds.intersects(&bounds) {
                        return None;
                    }
                    let mut element = img(image)
                        .w(bounds.size.width)
                        .h(bounds.size.height)
                        .aspect_ratio(bounds.size.width / bounds.size.height)
                        .object_fit(ObjectFit::Contain)
                        .rounded_sm()
                        .into_any_element();
                    element.layout_as_root(
                        bounds.size.map(gpui::AvailableSpace::Definite),
                        window,
                        cx,
                    );
                    element.prepaint_at(bounds.origin, window, cx);
                    Some(element)
                },
                |bounds, element, window, cx| {
                    if let Some(mut element) = element {
                        window.with_content_mask(Some(gpui::ContentMask { bounds }), |window| {
                            element.paint(window, cx);
                        });
                    }
                },
            )
            .w_full()
            .aspect_ratio(ratio)
            .max_h(theme::ui(height)),
        )
        .into_any_element()
    }

    fn open_capture(&self, id: &str, target: CaptureTarget, cx: &mut Context<Self>) {
        let Some(note) = self
            .frame
            .notes()
            .items()
            .iter()
            .find(|note| note.note == id)
        else {
            return;
        };
        let notes = self.frame.notes();
        let round = match target {
            CaptureTarget::Round(round) => Some(round),
            CaptureTarget::Pick { round, .. } => round,
            _ => None,
        };
        let text = match round {
            Some(round) => {
                let Some(entry) = note.history.iter().find(|entry| entry.round == round) else {
                    return;
                };
                &entry.text
            }
            None => &note.text,
        };
        let answered = notes.answered_pick(id, round);
        // An answer shows what its request was about: a pick, else the pin.
        let before = match target {
            CaptureTarget::Pinned => None,
            CaptureTarget::Pick { pick, .. } => Some(pick),
            CaptureTarget::Answer | CaptureTarget::Round(_) => answered,
        };
        let returned = match round {
            Some(round) => self.round_images.get(&(id.to_owned(), round)),
            None => self.images.get(id).filter(|_| before == answered),
        };
        let images = [
            match before {
                Some(pick) => self.picked.get(&(id.to_owned(), pick)),
                None => self.pinned.get(id),
            },
            returned,
        ];
        let after = matches!(target, CaptureTarget::Answer | CaptureTarget::Round(_));
        if images[usize::from(after)].is_none() {
            return;
        }
        let comparison = match returned {
            Some(_) => notes.comparison(id, round),
            None => Err("Returned image unavailable"),
        };
        cx.emit(NotesEvent::OpenCapture(OpenCapture {
            text: text.clone(),
            images: images.map(|image| image.map(|i| i.image.clone())),
            comparison,
            after,
            focus: self.stop(&target.id(id), cx),
        }));
    }
}

impl Render for NotesView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Drawn from the start: a first Link by keyboard gives it the keys
        // while the button that had them goes.
        let focus = self.link_focus.get_or_insert_with(|| cx.focus_handle());
        if std::mem::take(&mut self.restore_link_focus) && focus.contains_focused(window, cx) {
            focus.focus(window, cx);
        }
        self.panel(cx)
    }
}

/// Moves `list` by as little as shows what is at `bounds`, or the top of it
/// when it is higher than the list.
fn scroll_to(list: &ScrollHandle, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut App) {
    let view = list.bounds();
    let by = (view.bottom() - bounds.bottom()).min(px(0.));
    let by = by.max(view.top() - bounds.top());
    if by != px(0.) {
        list.set_offset(list.offset() + point(px(0.), by));
        window.defer(cx, |window, _| window.refresh());
    }
}

fn show_returned_slot(carried_round: Option<u64>, available: bool, cached: bool) -> bool {
    carried_round.is_none() || !available || cached
}

/// How a stop that is no button of the library shows that it has the keys.
fn marked(ring: gpui::Hsla) -> impl FnOnce(gpui::StyleRefinement) -> gpui::StyleRefinement {
    move |style| {
        style.bg(theme::SURFACE_3).shadow(vec![gpui::BoxShadow {
            color: ring,
            offset: point(px(0.), px(0.)),
            blur_radius: px(0.),
            spread_radius: px(2.),
            inset: false,
        }])
    }
}

fn wrapping_label() -> Div {
    div().min_w_0().max_w_full().whitespace_normal()
}

enum MemberState {
    Answered,
    Open,
    Resolved,
    /// Still open, without its element. The card says so for the others.
    Missing,
}

impl MemberState {
    fn of(frame: &Frame, note: &Note) -> Self {
        match note.status {
            NoteStatus::Answered => Self::Answered,
            NoteStatus::Resolved => Self::Resolved,
            _ if frame.notes().missing(note) && !frame.note_elsewhere(note) => Self::Missing,
            _ => Self::Open,
        }
    }

    fn label(&self) -> (&'static str, &'static str) {
        match self {
            Self::Answered => ("●", "answered"),
            Self::Open => ("○", "open"),
            Self::Resolved => ("✓", "resolved"),
            Self::Missing => ("!", "element missing"),
        }
    }
}

fn answered_without_picture(note: &Note) -> bool {
    note.status == NoteStatus::Answered && note.answer.as_ref().is_some_and(|a| !a.screenshot)
}

fn group_coverage(frame: &Frame, members: &[&Note]) -> String {
    use MemberState::*;
    let (mut answered, mut open, mut resolved, mut missing, mut without_picture) = (0, 0, 0, 0, 0);
    for note in members {
        match MemberState::of(frame, note) {
            Answered => answered += 1,
            Open => open += 1,
            Resolved => resolved += 1,
            Missing => missing += 1,
        }
        without_picture += usize::from(answered_without_picture(note));
    }
    [
        (answered, "● ", "answered"),
        (open, "○ ", "open"),
        (resolved, "✓ ", "resolved"),
        (missing, "! ", "missing"),
        (without_picture, "", "without a picture"),
    ]
    .into_iter()
    .filter(|(count, ..)| *count != 0)
    .map(|(count, mark, state)| format!("{mark}{count} {state}"))
    .collect::<Vec<_>>()
    .join(" · ")
}

const ANSWER_TOO_LARGE: &str = "The answer’s picture exceeded the storage limit.";

fn viewport_explanation(answer: &NoteAnswer) -> Option<&'static str> {
    answer.element_missing.then_some(if answer.screenshot {
        "Capture shows the page because the element was missing."
    } else {
        "The element was missing."
    })
}

fn capture_placeholder(available: bool, loading: bool, missing: &'static str) -> &'static str {
    match (available, loading) {
        (false, _) => missing,
        (true, true) => "Loading…",
        (true, false) => "Capture unavailable",
    }
}

/// What the button that picks an element for a reply says, and when to use it,
/// in a window that also does it with `keys`.
fn pick_hints(keys: Option<&str>) -> [SharedString; 2] {
    let (after, how) = match keys {
        Some(keys) => (format!(" ({keys})"), format!("press {keys}")),
        None => (String::new(), "choose Pick again".into()),
    };
    [
        format!("Pick an element for this reply{after}").into(),
        format!("To show an open menu or a hover, set it up on the page first, then {how}.").into(),
    ]
}

fn note_status(status: NoteStatus) -> &'static str {
    match status {
        NoteStatus::Draft => "Private",
        NoteStatus::Open => "Waiting",
        NoteStatus::Acknowledged => "Picked up",
        NoteStatus::Answered => "Answered",
        NoteStatus::Resolved => "Resolved",
        _ => "Unknown",
    }
}

/// GPUI uploads the entire decoded BGRA frame even at Fit. Check the
/// PNG header before either the thumbnail or the viewer requests it.
pub(crate) fn dimensions(bytes: &[u8]) -> Result<(u32, u32), &'static str> {
    let Some(header) = bytes.get(..24) else {
        return Err("Capture unavailable");
    };
    if !header.starts_with(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR") {
        return Err("Capture unavailable");
    }
    let w = u32::from_be_bytes(header[16..20].try_into().unwrap());
    let h = u32::from_be_bytes(header[20..24].try_into().unwrap());
    if w == 0 || h == 0 {
        return Err("Capture unavailable");
    }
    // At most 128 MiB per frame and within Metal's 2D texture limit.
    if w.max(h) > 16384 || u64::from(w) * u64::from(h) > 32 * 1024 * 1024 {
        return Err("Capture too large to display");
    }
    Ok((w, h))
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use gpui::{Modifiers, TestAppContext, VisualTestContext};
    use gpui_component::Root;

    use super::*;
    use crate::NotesFrame;
    use crate::ui::press_keys;

    type Events = Rc<RefCell<Vec<NotesEvent>>>;

    fn panel(
        cx: &mut TestAppContext,
        frame: &Frame,
        dispatch: bool,
    ) -> (Entity<NotesView>, Events, VisualTestContext) {
        cx.update(crate::ui::init);
        let events = Events::default();
        let heard = events.clone();
        let mut opened = None;
        let (_, window) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| {
                let mut view = NotesView::new(None, None);
                show(&mut view, frame, cx);
                view
            });
            cx.subscribe_in(
                &view,
                window,
                move |_, view, event: &NotesEvent, window, cx| {
                    match event {
                        NotesEvent::FocusField(field) => field.focus(window, cx),
                        NotesEvent::Act(action) if action.submits_edit() => {
                            view.update(cx, |view, cx| view.edit_dispatched(dispatch, cx));
                        }
                        NotesEvent::Act(action) if action.changes_group() => {
                            view.update(cx, |view, cx| view.group_dispatched(dispatch, cx));
                        }
                        _ => {}
                    }
                    heard.borrow_mut().push(event.clone());
                },
            )
            .detach();
            opened = Some(view.clone());
            Root::new(view, window, cx)
        });
        window.run_until_parked();
        (opened.unwrap(), events, window.clone())
    }

    fn show(view: &mut NotesView, frame: &Frame, cx: &mut Context<NotesView>) {
        view.set_facts(NotesFacts {
            shown: frame.active().map(|row| row.tab.clone()),
            can_act: true,
            agent: true,
            shareable: true,
            conn: Some(1),
            send_menu: true,
            ..NotesFacts::default()
        });
        view.set_frame(frame, cx);
    }

    fn frame(status: NoteStatus, pin: Option<Vec<u8>>) -> Frame {
        let mut frame = Frame::default();
        frame.opened(Tab("t1".into()));
        frame.opened(Tab("t2".into()));
        let note = Note {
            note: "n1".into(),
            tab: "t1".into(),
            url: "about:blank".into(),
            revision: 1,
            r#ref: "e1".into(),
            element: clast_browser_sdk::Untrusted {
                origin: "about:blank".into(),
                nonce: "fixture".into(),
                text: "button".into(),
            },
            text: "Original text".into(),
            request_revision: Some(1),
            round: Some(1),
            history: Vec::new(),
            linked_to: None,
            group: None,
            pick: None,
            legacy_locked: false,
            unreached: false,
            status,
            screenshot: pin.is_some(),
            answer: None,
        };
        frame.notes = NotesFrame::for_panel_test(vec![note], pin.map(|png| ("n1".into(), png)));
        frame
    }

    fn click(window: &mut VisualTestContext, selector: &'static str) {
        let at = window.debug_bounds(selector).expect(selector).center();
        window.simulate_click(at, Modifiers::none());
        window.run_until_parked();
    }

    fn submit_edit(window: &mut VisualTestContext) {
        click(window, "note-edit-n1");
        window.simulate_keystrokes("ctrl-a cmd-a");
        window.simulate_input("Changed text");
        click(window, "note-save");
    }

    fn grouped(statuses: &[NoteStatus]) -> Frame {
        let mut frame = frame(statuses[0], None);
        let first = &frame.notes().items()[0];
        let notes = statuses
            .iter()
            .enumerate()
            .map(|(index, status)| {
                let number = index + 1;
                Note {
                    note: format!("n{number}"),
                    group: Some("n1".into()),
                    request_revision: Some(number as u64),
                    status: *status,
                    ..first.clone()
                }
            })
            .collect();
        frame.notes = NotesFrame::for_panel_test(notes, None);
        frame
    }

    fn separate(statuses: &[NoteStatus]) -> Frame {
        let mut frame = grouped(statuses);
        let mut notes = frame.notes().items().to_vec();
        for note in &mut notes {
            note.group = None;
        }
        frame.notes = NotesFrame::for_panel_test(notes, None);
        frame
    }

    #[gpui::test]
    fn link_choosing_replaces_actions_and_escape_restores_them(cx: &mut TestAppContext) {
        let mut frame = separate(&[
            NoteStatus::Open,
            NoteStatus::Acknowledged,
            NoteStatus::Draft,
            NoteStatus::Open,
        ]);
        let mut notes = frame.notes().items().to_vec();
        notes[3].tab = "t2".into();
        frame.notes = NotesFrame::for_panel_test(notes, None);
        let (_, events, mut window) = panel(cx, &frame, true);
        assert!(window.debug_bounds("notes-other-tabs").is_some());
        assert!(window.debug_bounds("note-link-n2").is_some());
        assert!(window.debug_bounds("note-link-n3").is_none());
        click(&mut window, "note-link-n1");
        assert!(window.debug_bounds("note-choose-n1").is_some());
        assert!(window.debug_bounds("note-choose-n2").is_some());
        assert!(window.debug_bounds("note-choose-n3").is_none());
        assert!(window.debug_bounds("notes-other-tabs").is_none());
        assert!(window.debug_bounds("note-edit-n1").is_none());
        click(&mut window, "notes-link-confirm");
        assert!(
            !events
                .borrow()
                .iter()
                .any(|event| matches!(event, NotesEvent::Act(_)))
        );
        window.simulate_keystrokes("escape");
        window.run_until_parked();
        assert!(window.debug_bounds("notes-link-confirm").is_none());
        assert!(window.debug_bounds("note-edit-n1").is_some());
    }

    #[gpui::test]
    fn linking_only_offers_notes_on_the_page_that_wait_for_an_answer(cx: &mut TestAppContext) {
        let mut frame = separate(&[
            NoteStatus::Open,
            NoteStatus::Open,
            NoteStatus::Open,
            NoteStatus::Resolved,
        ]);
        let mut notes = frame.notes().items().to_vec();
        notes[1].url = "https://example.test/other".into();
        notes[2].tab = "t2".into();
        frame.notes = NotesFrame::for_panel_test(notes, None);
        let (_, _, mut window) = panel(cx, &frame, true);
        assert!(window.debug_bounds("note-link-n1").is_none());
        click(&mut window, "notes-other-tabs");
        assert!(window.debug_bounds("note-link-n3").is_none());
    }

    #[gpui::test]
    fn a_group_is_one_choice_and_a_second_group_has_a_visible_reason(cx: &mut TestAppContext) {
        let mut frame = grouped(&[NoteStatus::Open; 5]);
        let mut notes = frame.notes().items().to_vec();
        notes[2].group = Some("n3".into());
        notes[3].group = Some("n3".into());
        notes[4].group = None;
        frame.notes = NotesFrame::for_panel_test(notes, None);
        let (_, events, mut window) = panel(cx, &frame, true);
        click(&mut window, "note-link-n1");
        assert!(window.debug_bounds("note-member-n2").is_none());
        assert!(window.debug_bounds("note-choose-n2").is_none());
        assert!(window.debug_bounds("notes-link-group-reason").is_some());
        click(&mut window, "note-choose-n3");
        click(&mut window, "note-card-n5");
        click(&mut window, "notes-link-confirm");
        assert!(matches!(events.borrow().last(),
            Some(NotesEvent::Act(NotesAction::Link { notes, open }))
                if notes == &["n1", "n5"] && open == "n1"
        ));
    }

    #[gpui::test]
    fn the_chooser_keeps_eligible_choices_through_a_refusal_and_ends_on_tab_change(
        cx: &mut TestAppContext,
    ) {
        let mut frame = separate(&[NoteStatus::Open; 5]);
        let (view, events, mut window) = panel(cx, &frame, true);
        click(&mut window, "note-link-n1");
        click(&mut window, "note-choose-n2");
        click(&mut window, "note-choose-n3");
        click(&mut window, "note-choose-n4");
        click(&mut window, "note-choose-n5");
        click(&mut window, "notes-link-confirm");
        let mut notes = frame.notes().items().to_vec();
        notes[1].status = NoteStatus::Answered;
        notes[3].url = "https://example.test/other".into();
        notes.pop();
        frame.notes = NotesFrame::for_panel_test(notes, None);
        cx.update(|cx| {
            view.update(cx, |view, cx| {
                show(view, &frame, cx);
                view.finish_group(Some("Note n2 was answered.".into()), cx);
            })
        });
        window.run_until_parked();
        assert!(window.debug_bounds("notes-group-error").is_some());
        for choice in ["note-choose-n2", "note-choose-n4", "note-choose-n5"] {
            assert!(window.debug_bounds(choice).is_none());
        }
        assert_eq!(
            events
                .borrow()
                .iter()
                .filter(|event| matches!(event, NotesEvent::Act(_)))
                .count(),
            1,
        );
        click(&mut window, "notes-link-confirm");
        assert!(matches!(events.borrow().last(),
            Some(NotesEvent::Act(NotesAction::Link { notes, open }))
                if notes == &["n1", "n3"] && open == "n1"
        ));
        frame.tabs.select(&Tab("t2".into()));
        cx.update(|cx| view.update(cx, |view, cx| show(view, &frame, cx)));
        window.run_until_parked();
        assert!(window.debug_bounds("notes-link-confirm").is_none());
        assert!(window.debug_bounds("notes-group-error").is_none());
    }

    #[gpui::test]
    fn a_link_whose_answer_is_late_or_never_comes_blocks_nothing(cx: &mut TestAppContext) {
        for ended in [true, false] {
            let mut frame = separate(&[NoteStatus::Open; 2]);
            let (view, events, mut window) = panel(cx, &frame, true);
            click(&mut window, "note-link-n1");
            click(&mut window, "note-choose-n2");
            click(&mut window, "notes-link-confirm");
            let sent = events.borrow().len();
            click(&mut window, "notes-link-confirm");
            assert_eq!(events.borrow().len(), sent, "one request at a time");
            cx.update(|cx| {
                view.update(cx, |view, cx| {
                    if ended {
                        view.end_group_request(cx);
                    } else {
                        frame.tabs.select(&Tab("t2".into()));
                        show(view, &frame, cx);
                        view.finish_group(Some("Too late.".into()), cx);
                        assert_eq!(view.group_error, None, "it is about the other tab");
                        frame.tabs.select(&Tab("t1".into()));
                        show(view, &frame, cx);
                    }
                })
            });
            window.run_until_parked();
            assert!(window.debug_bounds("notes-group-error").is_none());
            click(&mut window, "note-link-n1");
            assert!(window.debug_bounds("notes-link-confirm").is_some());
        }
    }

    #[gpui::test]
    fn a_pick_on_the_page_ends_choosing_and_keeps_the_keys(cx: &mut TestAppContext) {
        let mut frame = separate(&[NoteStatus::Open; 2]);
        let (view, _, mut window) = panel(cx, &frame, true);
        click(&mut window, "note-link-n1");
        let bounds = clast_browser_sdk::Bounds {
            x: 0.,
            y: 0.,
            width: 10.,
            height: 10.,
        };
        frame.notes.pick_for_test(&Tab("t1".into()), bounds, false);
        cx.update(|cx| view.update(cx, |view, cx| show(view, &frame, cx)));
        window.run_until_parked();
        assert!(window.debug_bounds("notes-link-confirm").is_none());
        let page = window.update(|window, cx| {
            let page = cx.focus_handle();
            page.focus(window, cx);
            page
        });
        click(&mut window, "note-status-n1");
        window.update(|window, _| assert!(page.is_focused(window), "a card took the keys"));
        click(&mut window, "note-link-n1");
        assert!(window.debug_bounds("notes-link-confirm").is_none());
    }

    #[gpui::test]
    fn unlink_leaves_a_pick_the_keys_unless_the_panel_has_them(cx: &mut TestAppContext) {
        let mut frame = grouped(&[NoteStatus::Open; 2]);
        let bounds = clast_browser_sdk::Bounds {
            x: 0.,
            y: 0.,
            width: 10.,
            height: 10.,
        };
        frame.notes.pick_for_test(&Tab("t1".into()), bounds, false);
        frame.notes.open(Some("n1".into()));
        let (view, events, mut window) = panel(cx, &frame, false);
        let page = window.update(|window, cx| {
            let page = cx.focus_handle();
            page.focus(window, cx);
            page
        });
        click(&mut window, "note-unlink-n1");
        assert!(matches!(events.borrow().as_slice(),
            [NotesEvent::Act(NotesAction::Unlink(id))] if id == "n1"
        ));
        window.update(|window, _| assert!(page.is_focused(window), "Unlink took the keys"));

        // The button goes with the group, so the panel itself gets its keys.
        for by_keys in [true, false] {
            events.borrow_mut().clear();
            window.update(|window, cx| {
                let unlink = view.read(cx).stop(&"note-unlink-n1".into(), cx);
                unlink.focus(window, cx);
            });
            if by_keys {
                press_keys(&mut window, "enter");
            } else {
                click(&mut window, "note-unlink-n1");
            }
            assert!(matches!(events.borrow().as_slice(),
                [NotesEvent::FocusField(_), NotesEvent::Act(NotesAction::Unlink(id))] if id == "n1"
            ));
            window.update(|window, cx| {
                let panel = view.read(cx).link_focus.clone().unwrap();
                assert!(panel.is_focused(window), "by keys: {by_keys}");
            });
        }
    }

    #[gpui::test]
    fn each_paged_member_can_be_unlinked_at_any_status(cx: &mut TestAppContext) {
        for status in [
            NoteStatus::Draft,
            NoteStatus::Open,
            NoteStatus::Acknowledged,
            NoteStatus::Answered,
            NoteStatus::Resolved,
        ] {
            let mut frame = grouped(&[NoteStatus::Open, status]);
            frame.notes.open(Some("n2".into()));
            let (_, events, mut window) = panel(cx, &frame, true);
            assert!(window.debug_bounds("note-unlink-n1").is_none());
            click(&mut window, "note-unlink-n2");
            assert!(matches!(events.borrow().as_slice(),
                [NotesEvent::FocusField(_), NotesEvent::Act(NotesAction::Unlink(id))] if id == "n2"
            ));
        }
    }

    #[gpui::test]
    fn tab_and_space_choose_cards(cx: &mut TestAppContext) {
        let frame = separate(&[NoteStatus::Open, NoteStatus::Open]);
        let (view, events, mut window) = panel(cx, &frame, true);
        click(&mut window, "note-link-n1");
        // Cancel is the first tab stop, followed by the two checkboxes.
        // Link stays disabled until the second checkbox is chosen.
        window.simulate_keystrokes("tab tab tab");
        window.simulate_keystrokes("space");
        window.simulate_event(gpui::KeyUpEvent {
            keystroke: gpui::Keystroke::parse("space").unwrap(),
        });
        window.run_until_parked();
        click(&mut window, "notes-link-confirm");
        assert!(matches!(events.borrow().last(),
            Some(NotesEvent::Act(NotesAction::Link { notes, open }))
                if notes == &["n1", "n2"] && open == "n1"
        ));
        cx.update(|cx| view.update(cx, |view, cx| view.finish_group(None, cx)));
        window.run_until_parked();
        window.update(|window, cx| assert!(window.focused(cx).is_some()));
    }

    #[gpui::test]
    fn a_cards_actions_leave_its_status_whole_in_a_narrow_panel(cx: &mut TestAppContext) {
        let mut frame = grouped(&[NoteStatus::Open; 3]);
        let mut notes = frame.notes().items().to_vec();
        notes[2].group = None;
        frame.notes = NotesFrame::for_panel_test(notes, None);
        let (_, _, mut window) = panel(cx, &frame, true);
        window.simulate_resize(gpui::size(px(600.), px(500.)));
        window.run_until_parked();
        let status = window.debug_bounds("note-status-n1").unwrap();
        assert!(status.size.height < px(24.), "{status:?}");
        for action in ["note-edit-n1", "note-link-n1", "note-unlink-n1"] {
            let button = window.debug_bounds(action).unwrap();
            assert!(!button.intersects(&status), "{action}");
            assert!(button.right() <= px(252.), "{action} at {button:?}");
        }
    }

    #[gpui::test]
    fn link_confirmation_fits_at_252_pixels_and_at_150_percent(cx: &mut TestAppContext) {
        let frame = separate(&[NoteStatus::Open, NoteStatus::Open]);
        let (view, _, mut window) = panel(cx, &frame, true);
        window.simulate_resize(gpui::size(px(600.), px(260.)));
        window.run_until_parked();
        click(&mut window, "note-link-n1");
        let contains_controls = |window: &mut VisualTestContext, width: f32| {
            let bounds = gpui::Bounds::new(point(px(0.), px(0.)), gpui::size(px(width), px(260.)));
            for selector in ["notes-link-cancel", "notes-link-confirm"] {
                let button = window.debug_bounds(selector).expect(selector);
                assert_eq!(button.intersect(&bounds), button, "{selector} at {width}px");
            }
        };
        contains_controls(&mut window, 252.);
        window.update(|window, cx| {
            theme::set_interface_size(150, cx);
            window.set_rem_size(cx.theme().font_size);
            view.update(cx, |view, cx| {
                view.facts.fills = true;
                cx.notify();
            });
        });
        window.simulate_resize(gpui::size(px(420.), px(260.)));
        window.run_until_parked();
        contains_controls(&mut window, 420.);
        window.update(|_, cx| theme::set_interface_size(100, cx));
    }

    #[gpui::test]
    fn linked_members_with_different_words_save_only_the_shown_note(cx: &mut TestAppContext) {
        let mut frame = grouped(&[NoteStatus::Open; 2]);
        let mut notes = frame.notes().items().to_vec();
        notes[1].text = "Second request".into();
        frame.notes = NotesFrame::for_panel_test(notes, None);
        frame.notes.open(Some("n2".into()));
        let (_, events, mut window) = panel(cx, &frame, true);
        click(&mut window, "note-edit-n2");
        window.simulate_input(" again");
        assert!(window.debug_bounds("note-save-one").is_none());
        click(&mut window, "note-save");
        assert!(matches!(events.borrow().last(),
            Some(NotesEvent::Act(NotesAction::Edit { note, text, .. }))
                if note == "n2" && text == "Second request again"
        ));
    }

    #[gpui::test]
    fn a_group_shows_one_card_and_pages_to_the_open_member(cx: &mut TestAppContext) {
        let mut frame = grouped(&[NoteStatus::Open, NoteStatus::Open, NoteStatus::Open]);
        let mut notes = frame.notes().items().to_vec();
        notes.insert(
            1,
            Note {
                note: "n4".into(),
                group: None,
                ..notes[0].clone()
            },
        );
        frame.notes = NotesFrame::for_panel_test(notes, None);
        let (view, events, mut window) = panel(cx, &frame, true);
        let first = window.debug_bounds("note-card-n1").unwrap();
        let separate = window.debug_bounds("note-card-n4").unwrap();
        assert!(first.bottom() < separate.top());
        assert!(window.debug_bounds("note-card-n2").is_none());
        assert!(window.debug_bounds("note-card-n3").is_none());
        assert!(
            window.debug_bounds("note-member-n1").unwrap().left()
                < window.debug_bounds("note-member-n2").unwrap().left()
        );
        click(&mut window, "note-member-n2");
        assert!(matches!(events.borrow().as_slice(),
            [NotesEvent::Act(NotesAction::Open(Some(id)))] if id == "n2"
        ));
        frame.notes.open(Some("n2".into()));
        for opened in [Some("n2"), None, Some("n3")] {
            frame.notes.open(opened.map(str::to_owned));
            cx.update(|cx| view.update(cx, |view, cx| show(view, &frame, cx)));
            window.run_until_parked();
            let shown = if opened == Some("n3") {
                "note-card-n3"
            } else {
                "note-card-n2"
            };
            assert!(window.debug_bounds(shown).is_some());
            assert!(window.debug_bounds("note-card-n1").is_none());
        }
        let single = grouped(&[NoteStatus::Open]);
        cx.update(|cx| view.update(cx, |view, cx| show(view, &single, cx)));
        window.run_until_parked();
        assert!(window.debug_bounds("note-card-n1").is_some());
        assert!(window.debug_bounds("note-member-n1").is_none());
    }

    #[test]
    fn group_coverage_counts_each_status_and_answers_without_pictures() {
        let mut frame = grouped(&[
            NoteStatus::Open,
            NoteStatus::Acknowledged,
            NoteStatus::Answered,
            NoteStatus::Resolved,
            NoteStatus::Answered,
        ]);
        let mut notes = frame.notes().items().to_vec();
        let answer = NoteAnswer {
            round: Some(1),
            screenshot: false,
            text: "Done".into(),
            url: "about:blank".into(),
            revision: 1,
            element_missing: false,
        };
        notes[2].answer = Some(answer.clone());
        notes[4].answer = Some(NoteAnswer {
            screenshot: true,
            element_missing: true,
            ..answer
        });
        frame.notes = NotesFrame::for_panel_test(notes, None);
        let members: Vec<_> = frame.notes().items().iter().collect();
        assert_eq!(
            group_coverage(&frame, &members),
            "● 2 answered · ○ 2 open · ✓ 1 resolved · 1 without a picture"
        );
        assert_eq!(group_coverage(&frame, &members[..2]), "○ 2 open");
    }

    #[gpui::test]
    fn the_card_explains_missing_evidence(cx: &mut TestAppContext) {
        let mut frame = grouped(&[NoteStatus::Answered, NoteStatus::Answered]);
        let mut notes = frame.notes().items().to_vec();
        let answer = clast_browser_sdk::NoteAnswer {
            round: Some(1),
            screenshot: false,
            text: "Done".into(),
            url: "about:blank".into(),
            revision: 1,
            element_missing: false,
        };
        notes[0].answer = Some(answer.clone());
        notes[1].answer = Some(clast_browser_sdk::NoteAnswer {
            screenshot: true,
            element_missing: true,
            ..answer
        });
        frame.notes = NotesFrame::for_panel_test(notes, None);
        let (view, _, mut window) = panel(cx, &frame, true);
        assert!(window.debug_bounds("No picture when pinned.").is_some());
        assert!(
            window
                .debug_bounds("The answer’s picture exceeded the storage limit.")
                .is_some()
        );
        frame.notes.open(Some("n2".into()));
        cx.update(|cx| view.update(cx, |view, cx| show(view, &frame, cx)));
        window.run_until_parked();
        assert!(
            window
                .debug_bounds("Capture shows the page because the element was missing.")
                .is_some()
        );
    }

    #[gpui::test]
    fn a_group_edit_can_save_all_matching_members_or_only_this_one(cx: &mut TestAppContext) {
        let frame = grouped(&[NoteStatus::Draft, NoteStatus::Open, NoteStatus::Draft]);
        let (_, events, mut window) = panel(cx, &frame, false);
        click(&mut window, "note-edit-n1");
        window.simulate_input("!");
        click(&mut window, "note-save");
        assert!(matches!(events.borrow().last(),
            Some(NotesEvent::Act(NotesAction::EditGroup { members, text }))
                if members == &[("n1".into(), 1), ("n2".into(), 2), ("n3".into(), 3)] && text == "Original text!"
        ));
        click(&mut window, "note-save-one");
        assert!(matches!(events.borrow().last(),
            Some(NotesEvent::Act(NotesAction::Edit { note, request_revision: 1, text }))
                if note == "n1" && text == "Original text!"
        ));
    }

    #[gpui::test]
    fn members_with_the_same_words_save_together_when_another_differs(cx: &mut TestAppContext) {
        let mut frame = grouped(&[NoteStatus::Open; 3]);
        let mut notes = frame.notes().items().to_vec();
        notes[0].text = "Only here".into();
        frame.notes = NotesFrame::for_panel_test(notes, None);
        frame.notes.open(Some("n2".into()));
        let (_, events, mut window) = panel(cx, &frame, true);
        click(&mut window, "note-edit-n2");
        window.simulate_input("!");
        click(&mut window, "note-save");
        assert!(matches!(events.borrow().last(),
            Some(NotesEvent::Act(NotesAction::EditGroup { members, .. }))
                if members == &[("n2".into(), 2), ("n3".into(), 3)]
        ));
    }

    #[gpui::test]
    fn a_refused_group_member_leaves_the_words_in_the_editor(cx: &mut TestAppContext) {
        for error_first in [true, false] {
            let mut frame = grouped(&[NoteStatus::Open; 3]);
            let (view, events, mut window) = panel(cx, &frame, true);
            submit_edit(&mut window);
            assert!(matches!(
                events.borrow().last(),
                Some(NotesEvent::Act(NotesAction::EditGroup { members, .. })) if members.len() == 3
            ));
            let events_before = events.borrow().len();
            click(&mut window, "note-member-n2");
            assert_eq!(events.borrow().len(), events_before);
            let mut notes = frame.notes().items().to_vec();
            for index in [0, 2] {
                notes[index].text = "Changed text".into();
                notes[index].request_revision = Some(4);
            }
            notes[1].status = NoteStatus::Acknowledged;
            frame.notes = NotesFrame::for_panel_test(notes, None);
            frame.notes.open(Some("n2".into()));
            let finish = |view: &mut NotesView, cx: &mut Context<NotesView>| {
                view.finish_edit(
                    Some("Could not save these notes:\nn2: request picked up".into()),
                    cx,
                );
            };
            cx.update(|cx| {
                view.update(cx, |view, cx| {
                    if error_first {
                        finish(view, cx);
                    }
                    show(view, &frame, cx);
                    if !error_first {
                        finish(view, cx);
                    }
                })
            });
            window.run_until_parked();
            assert!(
                window.debug_bounds("note-follow-up").is_none(),
                "Save as draft"
            );
            assert!(window.debug_bounds("note-save").is_some());
            assert!(window.debug_bounds("note-edit-error").is_some());
            assert!(window.debug_bounds("note-card-n2").is_none());
            cx.read(|cx| {
                let view = view.read(cx);
                let edit = view.edit.as_ref().unwrap();
                assert_eq!(edit.note, "n1");
                assert_eq!(edit.revision, 4);
                assert!(!edit.pending);
                assert_eq!(view.unsent(cx).unwrap(), "Changed text");
            });
        }
    }

    #[gpui::test]
    fn a_note_can_open_an_independent_note_on_the_same_element(cx: &mut TestAppContext) {
        let mut frame = grouped(&[NoteStatus::Open, NoteStatus::Open]);
        let mut notes = frame.notes().items().to_vec();
        notes.push(Note {
            note: "n3".into(),
            group: None,
            ..notes[1].clone()
        });
        frame.notes = NotesFrame::for_panel_test(notes, None);
        frame.notes.set_shared_notes_for_test("t1", &["n2", "n3"]);
        frame.notes.open(Some("n2".into()));
        let (_, events, mut window) = panel(cx, &frame, true);
        assert!(window.debug_bounds("note-also-n2-n1").is_none());
        click(&mut window, "note-also-n2-n3");
        assert!(matches!(events.borrow().as_slice(),
            [NotesEvent::Act(NotesAction::Open(Some(id)))] if id == "n3"
        ));
    }

    #[gpui::test]
    fn a_refused_edit_keeps_its_text_and_shows_the_error(cx: &mut TestAppContext) {
        let (view, events, mut window) = panel(cx, &frame(NoteStatus::Draft, None), true);
        submit_edit(&mut window);
        assert!(matches!(
            events.borrow().last(),
            Some(NotesEvent::Act(NotesAction::Edit { note, request_revision: 1, text }))
                if note == "n1" && text == "Changed text"
        ));
        cx.read(|cx| assert!(view.read(cx).edit.as_ref().unwrap().pending));
        cx.update(|cx| {
            view.update(cx, |view, cx| {
                view.finish_edit(Some("This note changed.".into()), cx);
            })
        });
        window.run_until_parked();
        cx.read(|cx| {
            let edit = view.read(cx).edit.as_ref().unwrap();
            assert!(!edit.pending);
            assert_eq!(edit.error.as_deref(), Some("This note changed."));
            assert_eq!(edit.input.editor.read(cx).value(), "Changed text");
        });
        assert!(window.debug_bounds("note-edit-error").is_some());
    }

    #[gpui::test]
    fn an_edit_the_window_cannot_send_does_not_wait_for_the_service(cx: &mut TestAppContext) {
        let (view, events, mut window) = panel(cx, &frame(NoteStatus::Draft, None), false);
        submit_edit(&mut window);
        assert!(matches!(
            events.borrow().last(),
            Some(NotesEvent::Act(NotesAction::Edit { note, .. })) if note == "n1"
        ));
        cx.read(|cx| {
            let edit = view.read(cx).edit.as_ref().unwrap();
            assert!(!edit.pending);
            assert_eq!(edit.input.editor.read(cx).value(), "Changed text");
        });
        assert!(window.debug_bounds("note-save").is_some());
    }

    /// A reopened note has the pick of its last request, and so has its history.
    #[gpui::test]
    fn a_pick_that_shows_twice_is_two_stops(cx: &mut TestAppContext) {
        let mut frame = frame(NoteStatus::Open, None);
        let mut note = frame.notes().items()[0].clone();
        note.pick = Some(clast_browser_sdk::NotePick {
            pick: 7,
            url: note.url.clone(),
            revision: 1,
            r#ref: "e1".into(),
            element: note.element.clone(),
        });
        note.history = vec![NoteRound {
            round: 1,
            request_revision: 1,
            text: note.text.clone(),
            pick: note.pick.clone(),
            status: NoteStatus::Resolved,
            answer: None,
            screenshot: false,
        }];
        frame.notes = NotesFrame::for_panel_test(vec![note], None);
        let (view, _, mut window) = panel(cx, &frame, true);
        view.update(&mut window, |view, cx| {
            let mut png = Vec::new();
            let mut header = png::Encoder::new(&mut png, 2, 1).write_header().unwrap();
            header.write_image_data(&[0, 255]).unwrap();
            header.finish().unwrap();
            let image = AnswerImage::new(&Arc::new(png));
            view.picked.insert(("n1".into(), 7), image);
            view.history_open.insert("n1".into());
            cx.notify();
        });
        window.run_until_parked();
        let first = view.read_with(&window, |view, cx| view.stop(&"note-edit-n1".into(), cx));
        window.update(|window, cx| first.focus(window, cx));
        let mut stops = Vec::new();
        for _ in 0..12 {
            press_keys(&mut window, "tab");
            let focus = window.update(|window, cx| window.focused(cx)).unwrap();
            stops.extend(view.read_with(&window, |view, _| view.stop_of(&focus)));
        }
        for pick in ["note-pick-n1-7-0", "note-pick-n1-7-1", "note-edit-n1"] {
            assert!(stops.iter().any(|stop| stop == pick), "{pick} in {stops:?}");
        }
    }

    #[gpui::test]
    fn escape_closes_an_editor_only_when_no_words_are_lost(cx: &mut TestAppContext) {
        for (status, button, words) in [
            (NoteStatus::Open, "note-edit-n1", "Original text"),
            (NoteStatus::Answered, "note-reply-n1", ""),
        ] {
            let (view, _, mut window) = panel(cx, &frame(status, None), true);
            let edited = |window: &mut VisualTestContext| {
                window.run_until_parked();
                view.read_with(window, |view, cx| {
                    let edit = view.edit.as_ref()?;
                    Some(edit.input.editor.read(cx).value().to_string())
                })
            };
            click(&mut window, button);
            assert_eq!(edited(&mut window).as_deref(), Some(words));
            press_keys(&mut window, "escape");
            assert_eq!(edited(&mut window), None);
            // The button has the keys again.
            press_keys(&mut window, "enter");
            assert_eq!(edited(&mut window).as_deref(), Some(words));

            window.simulate_input("!");
            // In the field, then on a button.
            let mut kept = format!("{words}!");
            for keys in ["escape", "tab escape shift-tab"] {
                press_keys(&mut window, keys);
                assert_eq!(edited(&mut window).as_ref(), Some(&kept));
                assert!(window.debug_bounds("note-kept").is_some(), "{keys}");
                window.simulate_input("?");
                kept.push('?');
                assert_eq!(edited(&mut window).as_ref(), Some(&kept));
                assert!(window.debug_bounds("note-kept").is_none());
            }
            // Cancel is the last button, before the card starts again.
            let focused = |window: &mut VisualTestContext| {
                let focus = window.update(|window, cx| window.focused(cx)).unwrap();
                view.read_with(window, |view, _| view.stop_of(&focus))
            };
            for _ in 0..12 {
                if !focused(&mut window).is_some_and(|stop| stop.ends_with("-cancel")) {
                    press_keys(&mut window, "tab");
                }
            }
            press_keys(&mut window, "enter");
            assert_eq!(edited(&mut window), None);
            assert_eq!(focused(&mut window).as_deref(), Some(button));
        }
    }

    #[gpui::test]
    fn a_disappearing_note_drops_its_edit(cx: &mut TestAppContext) {
        let mut frame = frame(NoteStatus::Draft, None);
        let (view, _, mut window) = panel(cx, &frame, true);
        click(&mut window, "note-edit-n1");
        assert!(window.debug_bounds("note-save").is_some());
        frame.notes = NotesFrame::default();
        cx.update(|cx| view.update(cx, |view, cx| view.set_frame(&frame, cx)));
        window.run_until_parked();
        cx.read(|cx| assert!(view.read(cx).edit.is_none()));
        assert!(window.debug_bounds("note-save").is_none());
    }

    #[gpui::test]
    fn other_tabs_opens_to_keep_the_edit_on_show(cx: &mut TestAppContext) {
        let mut frame = frame(NoteStatus::Draft, None);
        let (view, _, mut window) = panel(cx, &frame, true);
        click(&mut window, "note-edit-n1");
        cx.read(|cx| assert!(!view.read(cx).others));
        assert!(frame.tabs.select(&Tab("t2".into())));
        cx.update(|cx| view.update(cx, |view, cx| show(view, &frame, cx)));
        window.run_until_parked();
        cx.read(|cx| assert!(view.read(cx).others));
        assert!(window.debug_bounds("note-save").is_some());
    }

    /// #969: the cards do not shrink, so the title gave way.
    #[gpui::test]
    fn the_page_title_keeps_its_height_in_a_list_that_scrolls(cx: &mut TestAppContext) {
        let (view, _, mut window) = panel(cx, &separate(&[NoteStatus::Open]), true);
        let height = |window: &mut VisualTestContext| {
            let title = window.debug_bounds("notes-page-title").unwrap();
            title.size.height
        };
        window.simulate_resize(gpui::size(px(600.), px(400.)));
        window.run_until_parked();
        let fits = height(&mut window);
        assert!(fits > px(10.), "{fits:?}");
        window.update(|_, cx| {
            view.update(cx, |view, cx| {
                // As high as the window, as in the app.
                view.facts.fills = true;
                view.set_frame(&separate(&[NoteStatus::Open; 12]), cx);
                cx.notify();
            });
        });
        window.run_until_parked();
        let last = window.debug_bounds("note-card-n12").unwrap();
        assert!(last.bottom() > px(400.), "more cards than fit: {last:?}");
        assert_eq!(height(&mut window), fits);
    }

    /// #1039: the longest line of states a note can have, in the Mac panel.
    #[gpui::test]
    fn edit_stays_in_a_card_with_a_long_line_of_states(cx: &mut TestAppContext) {
        let mut frame = frame(NoteStatus::Open, None);
        let mut note = frame.notes().items()[0].clone();
        note.unreached = true;
        note.round = Some(12);
        note.answer = Some(clast_browser_sdk::NoteAnswer {
            round: Some(12),
            screenshot: false,
            text: "Done".into(),
            url: "about:blank".into(),
            revision: 1,
            element_missing: true,
        });
        frame.notes = NotesFrame::for_panel_test(vec![note], None);
        let (_, _, mut window) = panel(cx, &frame, true);
        let width = gpui::px(220.);
        window.simulate_resize(gpui::size(width, gpui::px(520.)));
        window.run_until_parked();
        let edit = window.debug_bounds("note-edit-n1").unwrap();
        let card = window.debug_bounds("note-card-n1").unwrap();
        assert!(
            edit.right() < card.right(),
            "{edit:?} extends past {card:?}"
        );
        click(&mut window, "note-edit-n1");
        assert!(window.debug_bounds("note-field").is_some());
    }

    #[gpui::test]
    fn a_sent_note_no_agent_has_offers_to_send_it_again(cx: &mut TestAppContext) {
        let mut frame = frame(NoteStatus::Open, None);
        let (view, events, mut window) = panel(cx, &frame, true);
        let button = "note-send-again-n1";
        assert!(window.debug_bounds(button).is_none(), "an agent has it");
        let mut note = frame.notes().items()[0].clone();
        note.unreached = true;
        frame.notes = NotesFrame::for_panel_test(vec![note], None);
        // With an agent on the tab, one that joined the window, and nobody.
        for (agent, joined, unread) in [
            (true, false, true),
            (true, true, false),
            (false, false, true),
        ] {
            window.update(|_, cx| {
                view.update(cx, |view, cx| {
                    show(view, &frame, cx);
                    (view.facts.agent, view.facts.joined) = (agent, joined);
                    assert_eq!(view.unread(&frame.notes().items()[0]), unread);
                })
            });
            window.run_until_parked();
            let offered = window.debug_bounds(button).is_some();
            assert_eq!(offered, unread && agent);
            if offered {
                click(&mut window, button);
                assert!(matches!(
                    events.borrow().as_slice(),
                    [NotesEvent::Act(NotesAction::SendAgain(id))] if id == "n1"
                ));
            }
        }
    }

    #[gpui::test]
    fn send_and_its_menu_ask_the_window_to_hand_over_the_tab(cx: &mut TestAppContext) {
        let (_, events, mut window) = panel(cx, &frame(NoteStatus::Draft, None), true);
        click(&mut window, "send-notes");
        click(&mut window, "send-notes-menu");
        let events = events.borrow();
        let [
            NotesEvent::Handover(target, HandoverWay::Send),
            NotesEvent::SendMenu {
                target: menu_target,
                at,
                items,
            },
        ] = events.as_slice()
        else {
            panic!("expected Send followed by its menu");
        };
        assert_eq!(target.tab, Some(Tab("t1".into())));
        assert_eq!(target.conn, Some(1));
        assert_eq!(menu_target.tab, target.tab);
        assert_eq!(menu_target.conn, target.conn);
        assert_eq!(
            *at,
            window
                .debug_bounds("send-notes-menu")
                .unwrap()
                .bottom_right()
        );
        assert_eq!(
            items,
            &[
                ("Send 1 from this tab".into(), true),
                ("Copy for Agent".into(), true)
            ]
        );
    }

    #[gpui::test]
    fn resolve_and_reply_ask_for_actions_on_the_answered_note(cx: &mut TestAppContext) {
        let (_, events, mut window) = panel(cx, &frame(NoteStatus::Answered, None), true);
        click(&mut window, "note-status-n1");
        click(&mut window, "note-reply-n1");
        window.simulate_input("Please try again");
        click(&mut window, "note-reply-send");
        let events = events.borrow();
        assert!(matches!(
            events.as_slice(),
            [
                NotesEvent::Act(NotesAction::Resolve(resolved)),
                NotesEvent::FocusField(_),
                NotesEvent::Act(NotesAction::Reply { note, request_revision: 1, text, pick: None }),
            ] if resolved == "n1" && note == "n1" && text == "Please try again"
        ));
    }

    #[gpui::test]
    fn a_thumbnail_asks_for_its_capture_and_returns_focus_to_it(cx: &mut TestAppContext) {
        let mut png = Vec::new();
        png::Encoder::new(&mut png, 1, 1)
            .write_header()
            .unwrap()
            .write_image_data(&[128])
            .unwrap();
        let (view, events, mut window) =
            panel(cx, &frame(NoteStatus::Draft, Some(png.clone())), true);
        click(&mut window, "note-before-n1");
        let events = events.borrow();
        let [NotesEvent::OpenCapture(capture)] = events.as_slice() else {
            panic!("expected only a request to open the capture");
        };
        assert_eq!(capture.text, "Original text");
        assert_eq!(capture.images[0].as_ref().unwrap().bytes, png);
        assert!(capture.images[1].is_none());
        assert_eq!(capture.comparison, Err("Returned image unavailable"));
        assert!(!capture.after);
        let stop = cx.read(|cx| view.read(cx).stop_of(&capture.focus));
        assert_eq!(stop.as_deref(), Some("note-before-n1"));
    }

    #[gpui::test]
    fn only_changed_words_are_unsent(cx: &mut TestAppContext) {
        let (view, _, mut window) = panel(cx, &frame(NoteStatus::Draft, None), true);
        let unsent = |window: &mut VisualTestContext| {
            window.read(|cx| view.read(cx).unsent(cx).map(String::from))
        };
        assert_eq!(unsent(&mut window), None);
        click(&mut window, "note-edit-n1");
        assert_eq!(unsent(&mut window), None, "as it was saved");
        window.simulate_input(", but new");
        assert_eq!(
            unsent(&mut window).as_deref(),
            Some("Original text, but new"),
            "typed at the end"
        );
    }

    #[gpui::test]
    fn the_enter_shortcut_saves_an_edit_and_sends_a_reply(cx: &mut TestAppContext) {
        let press = |window: &mut VisualTestContext, words: &str| {
            window.simulate_input(words);
            window.simulate_keystrokes("secondary-enter");
            window.run_until_parked();
        };
        let mut frame = frame(NoteStatus::Draft, None);
        let (view, events, mut window) = panel(cx, &frame, false);
        click(&mut window, "note-edit-n1");
        press(&mut window, "!");
        assert!(matches!(
            events.borrow().last(),
            Some(NotesEvent::Act(NotesAction::Edit { text, .. })) if text == "Original text!"
        ));

        // The note changed meanwhile: the button keeps the words in a draft.
        let mut note = frame.notes().items()[0].clone();
        note.request_revision = Some(2);
        frame.notes = NotesFrame::for_panel_test(vec![note.clone()], None);
        cx.update(|cx| view.update(cx, |view, cx| view.set_frame(&frame, cx)));
        press(&mut window, "!");
        assert!(matches!(
            events.borrow().last(),
            Some(NotesEvent::Act(NotesAction::FollowUp { text, .. })) if text == "Original text!!"
        ));

        note.status = NoteStatus::Answered;
        frame.notes = NotesFrame::for_panel_test(vec![note.clone()], None);
        cx.update(|cx| {
            view.update(cx, |view, cx| {
                view.finish_edit(None, cx);
                view.set_frame(&frame, cx);
            })
        });
        window.run_until_parked();
        click(&mut window, "note-reply-n1");
        let heard = events.borrow().len();
        press(&mut window, "");
        assert_eq!(events.borrow().len(), heard, "nothing to send");
        press(&mut window, "Darker");
        assert!(matches!(
            &events.borrow()[heard..],
            [NotesEvent::Act(NotesAction::Reply { text, .. })] if text == "Darker"
        ));

        note.request_revision = Some(3);
        frame.notes = NotesFrame::for_panel_test(vec![note], None);
        cx.update(|cx| view.update(cx, |view, cx| view.set_frame(&frame, cx)));
        press(&mut window, "!");
        assert!(matches!(
            &events.borrow()[heard + 1..],
            [NotesEvent::Act(NotesAction::FollowUp { text, .. })] if text == "Darker!"
        ));
    }

    #[test]
    fn a_window_without_keys_for_a_pick_names_its_button() {
        let [tooltip, advice] = pick_hints(Some("⌥⌘P"));
        assert_eq!(tooltip, "Pick an element for this reply (⌥⌘P)");
        assert!(advice.ends_with("on the page first, then press ⌥⌘P."));
        let [tooltip, advice] = pick_hints(None);
        assert_eq!(tooltip, "Pick an element for this reply");
        assert!(advice.ends_with("on the page first, then choose Pick again."));
    }

    #[test]
    fn reopened_answers_label_missing_captures_but_defer_available_ones() {
        assert!(super::show_returned_slot(Some(2), false, false));
        assert!(!super::show_returned_slot(Some(2), true, false));
        assert!(super::show_returned_slot(Some(2), true, true));
    }

    #[test]
    fn the_send_button_offers_copy_for_agent_without_an_agent() {
        use super::{Handover, HandoverWay};
        let notes = |agent, drafts, waiting| Handover {
            target: super::HandoverTarget {
                tab: Some(clast_browser_sdk::Tab("t1".into())),
                conn: Some(1),
            },
            agent,
            shareable: true,
            drafts,
            waiting,
            ready: true,
        };
        let button = |handover: &Handover| handover.item(handover.main());
        let copy = "Copy for Agent".to_owned();

        assert_eq!(button(&notes(false, 2, 0)), (copy.clone(), true));
        assert_eq!(
            button(&notes(true, 2, 0)),
            ("Send 2 from this tab".into(), true)
        );
        // The menu keeps the other way, also for notes nobody received.
        assert!(notes(false, 2, 0).item(HandoverWay::Send).1);
        assert!(notes(true, 2, 0).item(HandoverWay::Copy).1);
        assert!(notes(false, 0, 1).item(HandoverWay::Copy).1);

        assert_eq!(button(&notes(true, 0, 0)), ("Send".into(), false));
        assert_eq!(button(&notes(false, 0, 0)), (copy.clone(), false));
        let editing = Handover {
            ready: false,
            ..notes(false, 2, 0)
        };
        assert_eq!(button(&editing), (copy, false));
    }
}
