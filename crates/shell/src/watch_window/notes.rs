//! Notes on the watched Chromium tab: the shared panel, picking an element
//! with the person's pointer, and the editor for a new note beside it.
//! [`watched_notes`] serves them on a connection of its own, which takes the
//! tab while the person picks and writes.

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
use tokio::sync::mpsc;

use super::{WatchWindow, content_size, hint};
use crate::drive::view_rect;
use crate::notes::TargetBox;
use crate::ui::notes::{HandoverWay, NotesEvent, NotesFacts, NotesView, OpenCapture};
use crate::ui::theme;
use crate::ui::viewer::{CaptureViewer, Captures, ViewerClosed};
use crate::watched_notes::{self, Command, Done};
use crate::{Frame, NotesAction, PickerState};

/// The editor's size at an interface size of 100%.
const EDITOR: [f32; 2] = [280., 114.];
/// What the editor keeps free around itself, and beside its element.
const MARGIN: f32 = 8.;
const GAP: f32 = 10.;

/// The panel beside the page, and a window too narrow for both.
const PANEL: f32 = 320.;
const NARROW_BELOW: f32 = 600.;
/// A window lower than this gives notes the room of the tabs and the address.
const LOW_BELOW: f32 = 320.;

/// Leaving the tab drops its notes' view, and these words with it.
const UNSENT: &str = "Finish or cancel your note before you leave this tab.";
const LOST: &str = "Dismiss the note that was not added before you leave this tab.";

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
    /// An Annotate the worker has not answered yet.
    arming: bool,
    editor: Option<Editor>,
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
            arming: false,
            editor: None,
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
    /// comes back while the person picks an element on it.
    fn notes_cover_page(&self, window: &Window) -> bool {
        self.notes.shown
            && !self.annotating()
            && self.control.dialog.is_none()
            && self.is_narrow(window)
    }

    /// The notes need the room of the tabs and the address.
    pub(super) fn notes_need_room(&self, window: &Window) -> bool {
        content_size(window).height < theme::ui(LOW_BELOW)
            && (self.annotating() || self.notes_cover_page(window))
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
        self.notes.shown |= field.is_some();
        if let Some(editor) = &self.notes.editor {
            field = Some(editor.input.focus_handle(cx));
        }
        if let Some(field) = field {
            field.focus(window, cx);
        }
        Some(unsent)
    }

    fn clear_unsent_notice(&mut self, cx: &App) {
        if [Some(UNSENT), Some(LOST)].contains(&self.strip_notice)
            && self.strip_notice != self.notes.unsent(cx)
        {
            self.clear_strip_notice();
        }
    }

    pub(super) fn start_notes(&mut self, window: &Window, cx: &mut Context<Self>) {
        let running = self.notes.commands.as_ref();
        if self.ended.is_some() || running.is_some_and(|commands| !commands.is_closed()) {
            return;
        }
        let (commands, received) = mpsc::unbounded_channel();
        let (updates, mut updated) = mpsc::channel(64);
        self.link.tasks.spawn(watched_notes::run(
            self.link.endpoint.clone(),
            self.link.session.clone(),
            self.tab.clone(),
            received,
            updates,
            |update| update,
        ));
        self.notes.commands = Some(commands);
        self.notes.listener = Some(cx.spawn_in(window, async move |view, window| {
            while let Some(update) = updated.recv().await {
                let shown = view.update_in(window, |view, window, cx| {
                    view.notes_update(update, window, cx);
                });
                if shown.is_err() {
                    break;
                }
            }
        }));
    }

    /// The watch is over: the worker answers what it has and ends. The notes
    /// stay on show.
    pub(super) fn stop_notes(&mut self, cx: &App) {
        let notes = &mut self.notes;
        notes.commands = None;
        notes.arming = false;
        notes.frame.notes.end_picks();
        let editor = notes.editor.take();
        notes
            .lost
            .extend(editor.and_then(|editor| editor.unfinished(cx)));
    }

    fn act_on_notes(
        &mut self,
        action: NotesAction,
        window: &Window,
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
            editor.settled = true;
        }
        self.clear_unsent_notice(cx);
        cx.notify();
        true
    }

    fn start_pick(&mut self, action: NotesAction, window: &mut Window, cx: &mut Context<Self>) {
        if self.act_on_notes(action, window, cx) {
            // The window has the keys: Escape ends the pick.
            self.focus.focus(window, cx);
        }
    }

    /// Escape and Cancel end the pick, and the words of its note go.
    pub(super) fn cancel_pick(&mut self, window: &Window, cx: &mut Context<Self>) {
        self.act_on_notes(NotesAction::Discard(self.tab.clone()), window, cx);
    }

    /// Sends the person's pointer over the page to the picker while they
    /// annotate, else to the page.
    pub(super) fn point(&self, input: DriveInput) {
        match &self.notes.commands {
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
            NotesEvent::Act(action) => {
                let sent = self.act_on_notes(action.clone(), window, cx);
                if matches!(
                    action,
                    NotesAction::Edit { .. }
                        | NotesAction::Reply { .. }
                        | NotesAction::FollowUp { .. }
                ) {
                    view.update(cx, |view, cx| view.edit_dispatched(sent, cx));
                }
            }
            NotesEvent::Handover(target, HandoverWay::Send) => {
                if let Some(tab) = target.tab.clone() {
                    self.act_on_notes(NotesAction::Send(tab), window, cx);
                }
            }
            NotesEvent::OpenCapture(capture) => self.open_viewer(capture, window, cx),
            NotesEvent::FocusField(field) => field.focus(window, cx),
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
        let ended = done == Done::Ended;
        if ended || done == Done::Annotate {
            self.notes.arming = false;
        }
        // The page left or the connection ended: the editor goes, but not
        // its words.
        let annotation = frame.notes().annotations.get(&self.tab.0);
        let gone = annotation.is_none();
        let editor = self.notes.editor.take_if(|_| gone);
        let closed = editor.is_some();
        let mut lost = editor.and_then(|editor| editor.unfinished(cx));
        let adding = self.notes.adding.take_if(|_| ended || done == Done::Add);
        if let Some(words) = adding.filter(|_| ended || error.is_some()) {
            match &mut self.notes.editor {
                Some(editor) => editor.settled = false,
                None => lost = Some(words),
            }
        }
        if ended {
            // The last notes stay, and with them what the person writes.
            self.notes.frame.notes.end_picks();
            let failed = error.clone();
            let failed = Some(failed.unwrap_or_else(|| "The notes were disconnected.".into()));
            let frame = self.notes.frame.clone();
            self.notes.view.update(cx, |view, cx| {
                view.set_frame(&frame, cx);
                view.finish_edit(failed, cx);
            });
        } else {
            // Drafts of an earlier watch, in its first frame, are not new.
            let before = &self.notes.frame;
            let drafts = |frame: &Frame| frame.notes().drafts_on(&self.tab);
            let connected = before.active().is_some();
            self.notes.shown |= connected && drafts(&frame) > drafts(before);
            let view = self.notes.view.clone();
            let reply = view.update(cx, |view, cx| {
                let words = view.unsent(cx);
                view.set_frame(&frame, cx);
                let kept = view.edit_focus(cx).is_some();
                if done == Done::Edit {
                    view.finish_edit(error.clone(), cx);
                }
                lost = lost.take().or(words.filter(|_| !kept));
                view.take_reply_focus(cx)
            });
            self.notes.frame = frame;
            if let Some(field) = reply {
                field.focus(window, cx);
            }
        }
        self.notes.lost.extend(lost);
        if done != Done::Edit && error.is_some() {
            self.notes.error = error;
        }
        self.show_target(window, cx);
        self.clear_unsent_notice(cx);
        if closed && !self.notes.focus[0].contains_focused(window, cx) {
            self.focus.focus(window, cx);
        }
        cx.notify();
    }

    /// Opens the editor for the picked element, or moves it there.
    fn show_target(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let notes = self.notes.frame.notes();
        let Some(annotation) = notes.annotations.get(&self.tab.0) else {
            return;
        };
        let (picks, moves) = (annotation.picks, annotation.moves());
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
        });
        let changed = editor.target != target;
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
                input.focus(window, cx);
            });
        }
    }

    fn add_note(&mut self, window: &Window, cx: &mut Context<Self>) {
        let editor = self.notes.editor.as_ref();
        if let Some(editor) = editor.filter(|editor| editor.target.is_some())
            && let Some(text) = editor.unfinished(cx)
        {
            let (tab, text) = (self.tab.clone(), text.trim().to_owned());
            self.act_on_notes(NotesAction::Queue { tab, text }, window, cx);
        }
    }

    pub(super) fn annotate_button(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let picking = self.picker().is_some();
        let blocked = self.annotate_blocked(cx).filter(|_| !picking);
        let (label, tooltip) = match blocked {
            _ if picking => ("Cancel pick", "Cancel pick (Escape)"),
            Some(why) => ("Annotate", why),
            None => ("Annotate", "Pick an element and write a note on it"),
        };
        Button::new("annotate")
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

    pub(super) fn notes_button(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let label = if self.notes.shown {
            "Hide notes"
        } else {
            "Show notes"
        };
        Button::new("toggle-notes")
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
        let panel = (self.notes.shown && (covers || !self.is_narrow(window))).then(|| {
            let facts = NotesFacts {
                shown: Some(self.tab.clone()),
                can_act: self.ended.is_none(),
                repick_blocked: self.annotate_blocked(cx),
                agent: true,
                stays_on_tab: true,
                scroll: Some(self.notes.scroll.clone()),
                fills: true,
                ..NotesFacts::default()
            };
            self.notes.view.update(cx, |view, _| view.set_facts(facts));
            div()
                .debug_selector(|| "notes".into())
                .track_focus(&self.notes.focus[0])
                .flex_none()
                .h_full()
                .map(|panel| match covers {
                    true => panel.w_full(),
                    false => panel.w(theme::ui(PANEL).min(content_size(window).width * 0.42)),
                })
                .child(self.notes.view.clone())
        });
        let view = cx.entity();
        let beside = self.editor_place();
        let editor = self.note_editor(beside, cx);
        let (docked, floating) = match beside {
            Some(_) => (None, editor),
            None => (editor, None),
        };
        div()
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
                    .flex_col()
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
                    .child(page.children(floating))
            }))
            .children(panel)
    }

    fn is_narrow(&self, window: &Window) -> bool {
        content_size(window).width < theme::ui(NARROW_BELOW)
    }

    /// Where the editor goes beside its element, from the page area's top
    /// left corner. `None` where no side has the room, or while nobody knows
    /// where the element is: the page does not say where a scroll moved it.
    fn editor_place(&self) -> Option<[f32; 2]> {
        let target = self.notes.editor.as_ref()?.target.as_ref()?;
        if self.notes.frame.notes().target_moved(&self.tab) {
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
        )
    }

    fn note_editor(
        &self,
        place: Option<[f32; 2]>,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement + use<>> {
        let editor = self.notes.editor.as_ref()?;
        let theme = cx.theme();
        let room = self.notes.room - size(px(MARGIN * 2.), px(MARGIN * 2.));
        let picked = editor.target.is_some();
        let empty = editor.unfinished(cx).is_none();
        let card = div()
            .id("note-editor")
            .debug_selector(|| "note-editor".into())
            .track_focus(&self.notes.focus[1])
            .w(theme::ui(EDITOR[0]).min(room.width))
            .h(theme::ui(EDITOR[1]).min(room.height))
            .map(|card| match place {
                Some([x, y]) => card.absolute().left(px(x)).top(px(y)),
                None => card.flex_none().m(px(MARGIN)).self_end(),
            })
            .occlude()
            .cursor_default()
            .flex()
            .flex_col()
            .gap(theme::ui(6.))
            .p(theme::ui(8.))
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
                if enter.secondary {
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
                    let undo = NotesAction::UndoMove(view.tab.clone());
                    view.act_on_notes(undo, window, cx);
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
                div().flex_1().min_h_0().child(
                    Textarea::new(&editor.input)
                        .aria_label("Note text")
                        .h(relative(1.))
                        .w_full(),
                ),
            )
            .child(
                div()
                    .flex()
                    .flex_none()
                    .gap_2()
                    .child(
                        Button::new("undo-move")
                            .debug_selector(|| "undo-move".into())
                            .small()
                            .ghost()
                            .label(if picked { "Undo" } else { "Pick again" })
                            .disabled(editor.boundaries.is_empty())
                            .on_click(cx.listener(|view, _, window, cx| {
                                let undo = NotesAction::UndoMove(view.tab.clone());
                                view.act_on_notes(undo, window, cx);
                            })),
                    )
                    .child(div().flex_1())
                    .child(
                        Button::new("cancel-note")
                            .debug_selector(|| "cancel-note".into())
                            .small()
                            .ghost()
                            .label("Cancel")
                            .on_click(
                                cx.listener(|view, _, window, cx| view.cancel_pick(window, cx)),
                            ),
                    )
                    .child(
                        Button::new("add-note")
                            .debug_selector(|| "add-note".into())
                            .small()
                            .primary()
                            .label("Add")
                            .disabled(!picked || empty)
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
            origin.focus(window, cx);
            cx.notify();
        }
    }

    pub(super) fn capture_viewer(&self) -> Option<AnyElement> {
        let viewer = self.notes.viewer.as_ref()?;
        Some(viewer.view.clone().into_any_element())
    }
}

/// Where an editor of `size` has room beside the element at `[x, y, width,
/// height]` of an area: to its right, its left, below it, or above it.
fn beside([x, y, width, height]: [f32; 4], size: [f32; 2], area: [f32; 2]) -> Option<[f32; 2]> {
    let [right, bottom] = [0, 1].map(|axis| area[axis] - size[axis] - MARGIN);
    if right < MARGIN || bottom < MARGIN {
        return None;
    }
    let along = [x.clamp(MARGIN, right), y.clamp(MARGIN, bottom)];
    [
        [x + width + GAP, along[1]],
        [x - size[0] - GAP, along[1]],
        [along[0], y + height + GAP],
        [along[0], y - size[1] - GAP],
    ]
    .into_iter()
    .find(|[x, y]| (MARGIN..=right).contains(x) && (MARGIN..=bottom).contains(y))
}

#[cfg(test)]
mod tests {
    use clast_browser_sdk::{Note, NoteStatus, Tab, Untrusted};
    use gpui::{Modifiers, MouseButton, TestAppContext, VisualTestContext, point};

    use super::super::tests::{empty_page, watching};
    use super::super::{Command as PageCommand, Frame as Shot};
    use super::*;
    use crate::NotesFrame;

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
        frame.notes.pick_for_test(&Tab("t1".into()), bounds);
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
            pick: None,
            legacy_locked: false,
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

    /// Leaves for the session list; true when that dropped the tab's view.
    fn leaves(view: &Entity<WatchWindow>, cx: &mut VisualTestContext) -> bool {
        view.update_in(cx, |view, window, cx| {
            view.leave_for(None, window, cx);
            view.frame.is_none()
        })
    }

    #[test]
    fn the_editor_takes_the_first_side_of_its_element_with_room() {
        let area = [800., 600.];
        let at = |element| beside(element, EDITOR, area).unwrap();
        assert_eq!(at([10., 20., 80., 30.]), [100., 20.]);
        assert_eq!(at([700., 590., 80., 30.]), [410., 478.]);
        assert_eq!(at([0., 20., 800., 30.]), [8., 60.]);
        assert_eq!(at([0., 500., 800., 30.]), [8., 376.]);
        assert_eq!(beside([0., 0., 800., 600.], EDITOR, area), None);
        assert_eq!(beside([10., 20., 80., 30.], EDITOR, [270., 600.]), None);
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
    fn leaving_the_tab_waits_for_the_words_of_a_note(cx: &mut TestAppContext) {
        let (view, mut sent, cx) = noted(960., 650., 100, cx);
        let mut frame = blank();
        pick(&mut frame, 100.);
        update(&view, &frame, None, Done::Annotate, cx);
        cx.simulate_input("Make it green");
        assert!(!leaves(&view, cx));
        let other = super::super::StripTab::new("t2", "Another tab", "");
        view.update_in(cx, |view, window, cx| {
            assert_eq!(view.strip_notice.take(), Some(UNSENT));
            view.switch_to(&other, window, cx);
            assert_eq!(view.strip_notice, Some(UNSENT));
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
        view.read_with(cx, |view, _| assert_eq!(view.strip_notice, None));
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
                view.update(cx, |view, cx| view.end("The tab was closed.".into(), cx));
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
        let unsent = view.read_with(cx, |view, cx| view.notes.view.read(cx).unsent(cx));
        assert_eq!(unsent.as_deref(), Some("H"));
    }

    #[gpui::test]
    fn the_smallest_window_reaches_every_button(cx: &mut TestAppContext) {
        for percent in [100, 125, 150] {
            let (view, _sent, cx) = noted(420., 260., percent, cx);
            let window = gpui::Bounds::new(point(px(0.), px(0.)), size(px(420.), px(260.)));
            let inside = |cx: &mut VisualTestContext, selector: &'static str| {
                let bounds = cx.debug_bounds(selector).expect(selector);
                assert_eq!(
                    bounds.intersect(&window),
                    bounds,
                    "{selector} at {percent}%"
                );
                bounds
            };
            let mut frame = blank();
            pick(&mut frame, 100.);
            update(&view, &frame, None, Done::Annotate, cx);
            let editor = inside(cx, "note-editor");
            for button in ["undo-move", "cancel-note", "add-note", "annotate"] {
                inside(cx, button);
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
            assert!(page.size.height > px(8.), "{page:?} at {percent}%");
            assert!(!editor.intersects(&element), "it covers its element");
            update(&view, &answered(false), None, Done::Add, cx);
            click(cx, "toggle-notes");
            inside(cx, "send-notes");
            inside(cx, "toggle-notes");
            let panel = inside(cx, "notes");
            assert!(panel.size.width >= px(418.), "{panel:?} at {percent}%");
        }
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
