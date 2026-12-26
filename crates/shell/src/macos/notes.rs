use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

use clast_browser_sdk::{Note, NoteRound, NoteStatus, Tab};
use gpui::{
    App, AppContext as _, Bounds, Context, Div, Entity, FocusHandle, Focusable as _, Image,
    ImageFormat, ObjectFit, SharedString, Stateful, StyledImage as _, Subscription, Window, div,
    img, prelude::*,
};
use gpui_component::{
    ActiveTheme as _, Disableable as _, Selectable as _, Sizable as _, StyledExt as _,
    button::{Button, ButtonVariants as _},
    input::{InputEvent, Textarea, TextareaState},
};
use gpui_kit_assets::IconName;

use super::popup::Corner;
use super::share::ShareCommand;
use super::sidebar_hint::{Place, hinted};
use super::{Shell, focus_chrome, sidebar, theme};
use crate::notes::RoundCapture;
use crate::{Action, Frame, NotesAction, PickerState, TabCommand};

#[derive(Default)]
pub(super) struct NotesUi {
    pub(super) visible: bool,
    /// The Other tabs group is expanded; it starts collapsed.
    others: bool,
    pub(super) editors: HashMap<String, super::annotation::Composer>,
    // An answer may be replaced while its capture is open.
    capture_focus: HashMap<String, [FocusHandle; 2]>,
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
}

struct Composer {
    editor: Entity<TextareaState>,
    _events: Subscription,
}

struct NoteEdit {
    note: String,
    revision: u64,
    kind: EditorKind,
    input: Composer,
    pending: bool,
    error: Option<String>,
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
enum HandoverWay {
    /// To the agents that work here.
    Send,
    /// With a code for a new agent, which gets the notes when it claims the
    /// tab.
    Copy,
}

impl HandoverWay {
    const ALL: [Self; 2] = [Self::Send, Self::Copy];
}

/// The notes of the tab the Notes panel shows, as its Send buttons see them.
#[derive(Clone)]
struct Handover {
    tab: Option<Tab>,
    conn: Option<u64>,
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
    fn of(shell: &Shell, tab: Option<&Tab>, notes: &[&Note]) -> Self {
        let count = |status| notes.iter().filter(|note| note.status == status).count();
        let editing = shell.notes_ui().edit.as_ref().is_some_and(|edit| {
            notes
                .iter()
                .any(|note| note.note == edit.note && note.status == NoteStatus::Draft)
        });
        // Otherwise a watched agent's tab.
        let own = shell.watched_notes().is_none();
        let personal = shell.personal_tab().filter(|_| !own);
        let agent = match personal {
            Some(tab) => shell.personal.access(tab).is_some(),
            None => !own || tab.is_none_or(|tab| shell.has_note_agent(tab)),
        };
        Self {
            tab: tab.cloned(),
            conn: shell.share_conn(),
            agent,
            shareable: own || personal.is_some(),
            drafts: count(NoteStatus::Draft),
            waiting: count(NoteStatus::Open),
            ready: shell.can_act() && !editing,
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
                    self.ready && self.shareable && self.conn.is_some() && notes,
                )
            }
        }
    }
}

struct AnswerImage {
    png: Arc<Vec<u8>>,
    image: Arc<Image>,
    focus: FocusHandle,
}

impl AnswerImage {
    fn new(png: &Arc<Vec<u8>>, focus: &FocusHandle) -> Self {
        Self {
            focus: focus.clone(),
            png: png.clone(),
            image: Arc::new(Image::from_bytes(ImageFormat::Png, png.as_ref().clone())),
        }
    }
}

impl NotesUi {
    pub(super) fn finish_edit(&mut self, error: Option<String>, cx: &mut Context<Shell>) {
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
    }

    /// Follows the notes from `previous` to `next`; true for a new draft on
    /// the shown tab, which the panel opens for.
    pub(super) fn sync(&mut self, previous: &Frame, next: &Frame, cx: &mut Context<Shell>) -> bool {
        // A replaced browser context retires its notes. An invisible editor
        // must not prevent starting a new edit in the replacement context.
        if self.edit.as_ref().is_some_and(|edit| {
            !next
                .notes()
                .items()
                .iter()
                .any(|note| note.note == edit.note)
        }) {
            self.edit = None;
        }
        self.editors
            .retain(|id, _| next.notes().annotations.contains_key(id));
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
                    .or_insert_with(|| AnswerImage::new(png, &cx.focus_handle().tab_stop(true)));
            }
        }
        let picking = |frame: &Frame| {
            let edit = self.edit.as_ref()?;
            Some(frame.notes().repick(&edit.note)?.picking)
        };
        self.refocus |= picking(previous) == Some(true) && picking(next) == Some(false);
        let listed = |id: &String| next.notes().items().iter().any(|note| &note.note == id);
        self.capture_focus.retain(|id, _| listed(id));
        self.history_open.retain(listed);
        for note in next.notes().items() {
            let focus = self
                .capture_focus
                .entry(note.note.clone())
                .or_insert_with(|| std::array::from_fn(|_| cx.focus_handle().tab_stop(true)));
            if let Some(png) = next.notes().pinned_capture(&note.note) {
                self.pinned
                    .entry(note.note.clone())
                    .or_insert_with(|| AnswerImage::new(png, &focus[0]));
            }
            if let Some(png) = next.notes().capture(&note.note) {
                self.images
                    .entry(note.note.clone())
                    .or_insert_with(|| AnswerImage::new(png, &focus[1]));
            }
            for round in &note.history {
                if let Some(png) = next.notes().archived_capture(&note.note, round.round) {
                    self.round_images
                        .entry((note.note.clone(), round.round))
                        .or_insert_with(|| {
                            AnswerImage::new(png, &cx.focus_handle().tab_stop(true))
                        });
                }
            }
        }
        let Some(active) = next.active().map(|t| &t.tab) else {
            return false;
        };
        if previous.active().is_none_or(|tab| &tab.tab != active)
            && self.edit.as_ref().is_some_and(|edit| {
                next.notes()
                    .items()
                    .iter()
                    .any(|note| note.note == edit.note && note.tab != active.0)
            })
        {
            self.others = true;
        }
        next.notes().drafts_on(active) > previous.notes().drafts_on(active)
    }
}

impl Shell {
    pub(super) fn picker_button(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let active = self.notes_tab();
        let picker = active
            .as_ref()
            .and_then(|tab| self.notes_frame().notes().picker(tab));
        let picking = picker.is_some();
        let (picker_label, tooltip) = if picking {
            ("Cancel pick", "Cancel pick (Escape)")
        } else if let Some(why) = self.annotate_blocked() {
            ("Annotate", why)
        } else {
            ("Annotate", "Annotate")
        };
        let button = Button::new("pick-element")
            .ghost()
            .size(theme::ui(sidebar::TOOLBAR_BUTTON))
            .icon(IconName::SquareMousePointer)
            .selected(picking)
            .accessibility_label(picker_label)
            .disabled(
                !self.can_act()
                    || self.recording.recording_local(cx)
                    || active.is_none()
                    || self.annotate_blocked().is_some()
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

    /// The note a reply is being written to.
    pub(super) fn replying_to(&self) -> Option<&Note> {
        let edit = self.notes_ui().edit.as_ref()?;
        let mut notes = self.notes_frame().notes().items().iter();
        notes.find(|note| edit.kind == EditorKind::Reply && note.note == edit.note)
    }

    /// Why the person cannot pick an element for their reply to `note` now.
    fn repick_blocked(&self, note: &Note, cx: &App) -> Option<&'static str> {
        let tab = self.notes_tab().filter(|tab| tab.0 == note.tab);
        let Some(tab) = tab else {
            return Some("Show the note's tab to pick again");
        };
        if let Some(why) = self.annotate_blocked() {
            return Some(why);
        }
        if self.recording.recording_local(cx) || self.notes_frame().notes().picker(&tab).is_some() {
            return Some("Finish what you are doing on the page first");
        }
        None
    }

    /// Picks an element for the reply being written. By its shortcut the page
    /// keeps the focus, so a menu that is open there stays open.
    pub(super) fn pick_again(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(note) = self.replying_to().filter(|_| self.can_act()) else {
            return;
        };
        let pending = self.notes_ui().edit.as_ref().is_some_and(|e| e.pending);
        if pending || self.repick_blocked(note, cx).is_some() {
            return;
        }
        let action = NotesAction::PickAgain {
            note: note.note.clone(),
            tab: Tab(note.tab.clone()),
        };
        self.start_pick(action, window, cx);
    }

    /// Gives the reply's field the keys back after a pick.
    pub(super) fn refocus_reply(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !std::mem::take(&mut self.notes_ui_mut().refocus) {
            return;
        }
        let Some(edit) = &self.notes_ui().edit else {
            return;
        };
        let focus = edit.input.editor.focus_handle(cx);
        self.focus_note_field(&focus, window, cx);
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
        let label = if self.notes.visible {
            "Hide notes"
        } else {
            "Show notes"
        };
        let button = Button::new("toggle-notes")
            .ghost()
            .size(theme::ui(sidebar::TOOLBAR_BUTTON))
            .icon(IconName::StickyNote)
            .selected(self.notes.visible)
            .accessibility_label(label)
            .on_click(cx.listener(|shell, _, _, cx| {
                shell.notes.visible = !shell.notes.visible;
                if shell.notes.visible {
                    shell.start_watched_notes(cx);
                }
                shell.watch_note_agents();
                cx.notify();
            }));
        hinted("toggle-notes-hint", label, Place::Toolbar, button)
    }

    pub(super) fn notes_panel(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let notes = self.notes_frame().notes();
        // A watched tab that closed is not the one the notes moved on to.
        let shown = self.notes_tab();
        let active = self.notes_frame().active();
        let active = active.filter(|entry| shown.as_ref() == Some(&entry.tab));
        let active = active.map(|entry| {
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
            .w(theme::ui(320.))
            .max_w(gpui::relative(0.42))
            .flex_shrink_0()
            .flex()
            .flex_col()
            .border_l_1()
            .border_color(theme.border)
            .child(
                div()
                    .flex()
                    // In a narrow window the buttons go below the title.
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
            .when_some(notes.unavailable().map(str::to_owned), |panel, error| {
                panel.child(
                    div()
                        .px_3()
                        .py_2()
                        .text_sm()
                        .text_color(theme.danger)
                        .child(error),
                )
            })
            .child(
                div()
                    .id("notes-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .p_3()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .when_some(active.map(|(_, title)| title), |list, title| {
                        list.child(
                            div()
                                .text_xs()
                                .font_semibold()
                                .text_color(theme.muted_foreground)
                                .truncate()
                                .child(title),
                        )
                    })
                    .when(on_tab.is_empty(), |list| {
                        list.child(
                            div()
                                .text_sm()
                                .text_color(theme.muted_foreground)
                                .child("Use Annotate to leave a note."),
                        )
                    })
                    .children(on_tab.into_iter().map(|note| self.note_card(note, cx)))
                    .when(!others.is_empty(), |list| {
                        list.child(self.other_tabs_header(others.len(), cx)).when(
                            self.notes_ui().others,
                            |list| {
                                list.children(
                                    others.into_iter().map(|note| self.note_card(note, cx)),
                                )
                            },
                        )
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
                    .small()
                    .label(label)
                    .disabled(!enabled)
                    .on_click(cx.listener(move |shell, _, _, cx| {
                        shell.hand_over_notes(&handover, main, cx);
                    })),
            )
            .child(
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
                            .small()
                            .icon(IconName::ChevronDown)
                            .accessibility_label("More ways to send notes")
                            .disabled(!HandoverWay::ALL.iter().any(|way| menu.item(*way).1))
                            .on_click(cx.listener(move |shell, _, window, cx| {
                                let items = HandoverWay::ALL.map(|way| menu.item(way)).to_vec();
                                let menu = menu.clone();
                                shell.show_menu(
                                    items,
                                    arrow.get().bottom_right(),
                                    Corner::TopRight,
                                    window,
                                    cx,
                                    move |shell, index, cx| {
                                        shell.hand_over_notes(&menu, HandoverWay::ALL[index], cx);
                                    },
                                );
                            })),
                    ),
            )
    }

    fn hand_over_notes(&mut self, handover: &Handover, way: HandoverWay, cx: &mut Context<Self>) {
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

    fn other_tabs_header(&self, count: usize, cx: &mut Context<Self>) -> impl IntoElement {
        let open = self.notes_ui().others;
        let label = format!("Other tabs ({count})");
        div()
            .id("notes-other-tabs")
            .flex()
            .items_center()
            .gap_1()
            .pt_2()
            .border_t_1()
            .border_color(cx.theme().border)
            .cursor_pointer()
            .text_xs()
            .font_semibold()
            .text_color(cx.theme().muted_foreground)
            .child(if open {
                IconName::ChevronDown
            } else {
                IconName::ChevronRight
            })
            .child(label)
            .on_click(cx.listener(|shell, _, _, cx| {
                let notes = shell.notes_ui_mut();
                notes.others = !notes.others;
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
        if self.notes_ui().edit.is_some() || !self.can_act() {
            return;
        }
        let Some(note) = self
            .notes_frame()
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
                cx.new(|cx| TextareaState::new(window, cx).default_value(text))
            }
            EditorKind::Reply => {
                cx.new(|cx| TextareaState::new(window, cx).placeholder("Write a reply…"))
            }
        };
        let events = cx.subscribe(&editor, |_, _, event, cx| {
            if matches!(event, InputEvent::Change) {
                cx.notify();
            }
        });
        let field = editor.focus_handle(cx);
        self.focus_note_field(&field, window, cx);
        self.notes_ui_mut().edit = Some(NoteEdit {
            note: id.to_owned(),
            revision,
            kind,
            input: Composer {
                editor,
                _events: events,
            },
            pending: false,
            error: None,
        });
        cx.notify();
    }

    fn submit_note_edit(&mut self, follow_up: bool, cx: &mut Context<Self>) {
        let Some(edit) = self.notes_ui().edit.as_ref().filter(|edit| !edit.pending) else {
            return;
        };
        let text = edit.input.editor.read(cx).value().trim().to_owned();
        let repick = self.notes_frame().notes().repick(&edit.note);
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
            (false, EditorKind::Edit) => NotesAction::Edit {
                note: edit.note.clone(),
                request_revision: edit.revision,
                text,
            },
            (false, EditorKind::Reply) => NotesAction::Reply {
                note: edit.note.clone(),
                request_revision: edit.revision,
                text,
                pick,
            },
        };
        if self.act_on_notes(action, cx)
            && let Some(edit) = &mut self.notes_ui_mut().edit
        {
            edit.pending = true;
            edit.error = None;
            edit.input
                .editor
                .update(cx, |input, cx| input.set_readonly(true, cx));
        }
    }

    fn reply_editor(
        &self,
        note: &Note,
        edit: &NoteEdit,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let stale = EditorKind::Reply.revision(note) != Some(edit.revision);
        let repick = self.notes_frame().notes().repick(&note.note);
        // Sent now, the reply would go without what is being picked.
        let disabled = !self.can_act()
            || edit.pending
            || repick.is_some_and(|repick| repick.picking)
            || edit.input.editor.read(cx).value().trim().is_empty();
        let elsewhere = repick
            .and_then(|repick| repick.picked.as_ref())
            .is_some_and(|picked| !clast_browser_sdk::same_page(&picked.url, &note.url));
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                Textarea::new(&edit.input.editor)
                    .accessibility_id("note-reply-text")
                    .aria_label("Reply text")
                    .readonly(edit.pending)
                    .h(theme::ui(76.))
                    .w_full(),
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
                            Button::new("note-reply-send")
                                .accessibility_id("note-reply-send")
                                .small()
                                .primary()
                                .label("Send")
                                .disabled(disabled || elsewhere)
                                .on_click(cx.listener(|shell, _, _, cx| {
                                    shell.submit_note_edit(false, cx);
                                })),
                        )
                    })
                    .child(hinted(
                        "note-reply-new-hint",
                        "Save the reply as a linked private draft",
                        Place::Pointer,
                        Button::new("note-reply-new")
                            .accessibility_id("note-reply-new")
                            .small()
                            .outline()
                            .label("New note")
                            .disabled(disabled)
                            .on_click(cx.listener(|shell, _, _, cx| {
                                shell.submit_note_edit(true, cx);
                            })),
                    ))
                    .child(
                        Button::new("note-reply-cancel")
                            .accessibility_id("note-reply-cancel")
                            .small()
                            .ghost()
                            .label("Cancel")
                            .disabled(edit.pending)
                            .on_click(cx.listener(|shell, _, _, cx| shell.cancel_note_edit(cx))),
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
        let repick = self.notes_frame().notes().repick(&id);
        let picking = repick.is_some_and(|repick| repick.picking);
        let picked = repick.and_then(|repick| repick.picked.as_ref());
        let error = repick.and_then(|repick| repick.error.clone());
        let missed = repick.is_some_and(|repick| repick.missed);
        let next = match picked {
            Some(_) => "Your earlier pick stays.",
            None => "Pick again, or send the reply without it.",
        };
        let blocked = self.repick_blocked(note, cx).filter(|_| !picking);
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
                let image = self.notes_ui().picked.get(&(id.clone(), picked.pick));
                let target = CaptureTarget::Pick {
                    pick: picked.pick,
                    round: None,
                };
                area.child(
                    div()
                        .flex()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(thumbnail("New pick", image, 96., false, &id, target, cx)),
                )
            })
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(hinted(
                        "note-pick-again-hint",
                        blocked.unwrap_or("Pick an element for this reply (⌥⌘P)"),
                        Place::Pointer,
                        Button::new("note-pick-again")
                            .accessibility_id("note-pick-again")
                            .small()
                            .outline()
                            .icon(IconName::SquareMousePointer)
                            .label(if picking { "Cancel pick" } else { "Pick again" })
                            .disabled(!self.can_act() || pending || blocked.is_some())
                            .on_click(cx.listener(move |shell, _, window, cx| {
                                if picking {
                                    let stop = NotesAction::Discard(tab.clone());
                                    shell.act_on_notes(stop, cx);
                                } else {
                                    shell.pick_again(window, cx);
                                }
                            })),
                    ))
                    .when(picked.is_some() && !picking, |row| {
                        row.child(
                            Button::new("note-pick-remove")
                                .accessibility_id("note-pick-remove")
                                .small()
                                .ghost()
                                .label("Remove pick")
                                .disabled(!self.can_act() || pending)
                                .on_click(cx.listener(|shell, _, _, cx| {
                                    shell.act_on_notes(NotesAction::DropPick, cx);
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
                None if picked.is_none() => area.child(say(
                    theme.muted_foreground,
                    "To show an open menu or a hover, set it up on the page first, then press ⌥⌘P."
                        .into(),
                )),
                None => area,
            })
    }

    fn cancel_note_edit(&mut self, cx: &mut Context<Self>) {
        let edit = self.notes_ui().edit.as_ref().filter(|edit| !edit.pending);
        if let Some(edit) = edit {
            // Also for a pick this window has not heard of yet.
            if edit.kind == EditorKind::Reply {
                self.act_on_notes(NotesAction::DropPick, cx);
            }
            self.notes_ui_mut().edit = None;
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
        let disabled = !self.can_act()
            || edit.pending
            || note.request_revision.is_none()
            || edit.input.editor.read(cx).value().trim().is_empty();
        div()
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
            .child(
                Textarea::new(&edit.input.editor)
                    .accessibility_id("note-edit-text")
                    .aria_label("Edited note text")
                    .readonly(edit.pending)
                    .h(theme::ui(76.))
                    .w_full(),
            )
            .when_some(edit.error.clone(), |editor, error| {
                editor.child(div().text_sm().text_color(cx.theme().danger).child(error))
            })
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(
                        Button::new(if follow_up {
                            "note-follow-up"
                        } else {
                            "note-save"
                        })
                        .accessibility_id(if follow_up {
                            "note-follow-up"
                        } else {
                            "note-save"
                        })
                        .small()
                        .primary()
                        .label(if edit.pending {
                            "Saving…"
                        } else if follow_up {
                            "Save as draft"
                        } else {
                            "Save"
                        })
                        .disabled(disabled)
                        .on_click(cx.listener(move |shell, _, _, cx| {
                            shell.submit_note_edit(follow_up, cx);
                        })),
                    )
                    .child(
                        Button::new("note-edit-cancel")
                            .accessibility_id("note-edit-cancel")
                            .small()
                            .ghost()
                            .label("Cancel")
                            .disabled(edit.pending)
                            .on_click(cx.listener(|shell, _, _, cx| shell.cancel_note_edit(cx))),
                    ),
            )
    }

    fn note_history(&self, note: &Note, cx: &mut Context<Self>) -> impl IntoElement {
        let id = note.note.clone();
        let opened = self.notes_ui().history_open.contains(&id);
        let button = SharedString::from(format!("note-history-{id}"));
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                Button::new(button.clone())
                    .accessibility_id(button)
                    .small()
                    .ghost()
                    .selected(opened)
                    .label(if opened {
                        "Hide history"
                    } else {
                        "Show history"
                    })
                    .on_click(cx.listener(move |shell, _, _, cx| {
                        cx.stop_propagation();
                        if opened {
                            shell.notes_ui_mut().history_open.remove(&id);
                        } else {
                            shell.notes_ui_mut().history_open.insert(id.clone());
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
        let capture = self.notes_frame().notes().round_capture(&id, number);
        let image = self.notes_ui().round_images.get(&(id.clone(), number));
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
                entry.child(thumbnail(
                    label,
                    Some(image),
                    96.,
                    false,
                    &id,
                    CaptureTarget::Round(number),
                    cx,
                ))
            })
            .when(
                round.answer.is_some()
                    && (!round.screenshot || matches!(capture, Some(RoundCapture::Unavailable))),
                |entry| {
                    entry.child(
                        div()
                            .text_xs()
                            .text_color(style.muted_foreground)
                            .child("Capture unavailable"),
                    )
                },
            )
            .when(round.screenshot && image.is_none(), |entry| {
                let button = SharedString::from(format!("note-round-load-{id}-{number}"));
                let loading = matches!(capture, Some(RoundCapture::Loading));
                entry.child(
                    Button::new(button.clone())
                        .accessibility_id(button)
                        .small()
                        .outline()
                        .label(if loading {
                            "Loading capture…"
                        } else {
                            "Load capture"
                        })
                        .disabled(loading || !self.can_act())
                        .on_click(cx.listener(move |shell, _, _, cx| {
                            cx.stop_propagation();
                            let action = NotesAction::LoadRoundCapture {
                                note: id.clone(),
                                round: number,
                            };
                            shell.act_on_notes(action, cx);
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
        thumbnail(
            "Picked again",
            self.notes_ui().picked.get(&(id.to_owned(), pick)),
            height,
            self.notes_frame().notes().loading_images,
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
        let status = SharedString::from(format!("note-status-{id}"));
        div()
            .flex()
            .gap_2()
            .child(
                Button::new(status.clone())
                    .accessibility_id(status)
                    .small()
                    .outline()
                    .flex_1()
                    .label(if resolved { "Reopen" } else { "Resolve" })
                    .disabled(
                        !self.can_act()
                            || self
                                .notes_ui()
                                .edit
                                .as_ref()
                                .is_some_and(|edit| edit.note == id && edit.pending),
                    )
                    .on_click(cx.listener(move |shell, _, _, cx| {
                        cx.stop_propagation();
                        let action = if resolved {
                            NotesAction::Reopen(id.clone())
                        } else {
                            NotesAction::Resolve(id.clone())
                        };
                        shell.act_on_notes(action, cx);
                    })),
            )
            .when(EditorKind::Reply.revision(note).is_some(), |row| {
                let reply = SharedString::from(format!("note-reply-{reply_id}"));
                row.child(
                    Button::new(reply.clone())
                        .accessibility_id(reply)
                        .small()
                        .outline()
                        .flex_1()
                        .label("Reply")
                        .disabled(!self.can_act() || self.notes_ui().edit.is_some())
                        .on_click(cx.listener(move |shell, _, window, cx| {
                            cx.stop_propagation();
                            shell.begin_note_edit(&reply_id, EditorKind::Reply, window, cx);
                        })),
                )
            })
    }

    fn note_card(&self, note: &Note, cx: &mut Context<Self>) -> gpui::Stateful<gpui::Div> {
        let status = note_status(note.status);
        let theme = cx.theme().clone();
        let id = note.note.clone();
        let edit = self.notes_ui().edit.as_ref().filter(|edit| edit.note == id);
        let edit_id = id.clone();
        let request_edit = edit.filter(|edit| edit.kind == EditorKind::Edit);
        let opened = self.notes_frame().notes().opened() == Some(id.as_str());
        let loading = self.notes_frame().notes().loading_images;
        let carried_round = note.answer.as_ref().and_then(|answer| {
            answer
                .round
                .filter(|round| note.round.is_some_and(|current| *round != current))
        });
        let height = if opened { 180. } else { 96. };
        // On another page the element is not missing, only elsewhere (#950).
        let elsewhere = self.notes_frame().note_elsewhere(note);
        let missing = !elsewhere && self.notes_frame().notes().missing(note);
        let destination = self
            .notes_frame()
            .tabs()
            .iter()
            .find(|open| open.tab.0 == note.tab);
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
        let reachable =
            self.watched_notes().is_none() || self.notes_tab().is_some_and(|tab| tab.0 == note.tab);
        let tab = Tab(note.tab.clone());
        div()
            .id(SharedString::from(format!("note-{id}")))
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
                    .on_click(cx.listener(move |shell, _, _, cx| {
                        // A watch stays on its tab.
                        if open.is_some()
                            && !closed
                            && shell.watched_notes().is_none()
                            && shell
                                .notes_frame()
                                .active()
                                .is_none_or(|active| active.tab != tab)
                        {
                            shell.send(Action::Tab(TabCommand::Select(tab.clone())), cx);
                        }
                        shell.act_on_notes(NotesAction::Open(open.clone()), cx);
                    }))
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(
                        div()
                            .font_semibold()
                            .text_color(theme.foreground)
                            .child(id.clone()),
                    )
                    .child(status)
                    .when_some(note.round.filter(|round| *round > 1), |row, round| {
                        row.child(format!("Round {round}"))
                    })
                    .when(missing && !closed, |row| {
                        row.child(div().text_color(theme.danger).child("Element missing"))
                    })
                    .when(edit.is_none() && editable_revision(note).is_some(), |row| {
                        let button = SharedString::from(format!("note-edit-{id}"));
                        row.child(
                            Button::new(button.clone())
                                .accessibility_id(button)
                                .small()
                                .ghost()
                                .ml_auto()
                                .label("Edit")
                                .disabled(!self.can_act() || self.notes_ui().edit.is_some())
                                .on_click(cx.listener(move |shell, _, window, cx| {
                                    cx.stop_propagation();
                                    shell.begin_note_edit(&edit_id, EditorKind::Edit, window, cx);
                                })),
                        )
                    }),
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
                            Button::new(SharedString::from(format!("note-go-{id}")))
                                .small()
                                .outline()
                                .label("Go to page")
                                .disabled(!self.can_act() || !reachable)
                                .on_click(cx.listener(move |shell, _, _, cx| {
                                    // The card around it opens the note on click.
                                    cx.stop_propagation();
                                    let action = NotesAction::GoToPage(go_to.clone());
                                    shell.act_on_notes(action, cx);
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
                    .child(thumbnail(
                        "Original",
                        self.notes_ui().pinned.get(&id),
                        height,
                        note.screenshot && loading,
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
                                self.notes_ui().images.contains_key(&id),
                            )
                        }),
                        |row, answer| {
                            let label = if answer.element_missing {
                                "Returned · viewport"
                            } else {
                                "Returned"
                            };
                            row.child(thumbnail(
                                label,
                                self.notes_ui().images.get(&id),
                                height,
                                answer.screenshot && loading,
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
                        .when(answer.element_missing && answer.screenshot, |answer| {
                            answer.child(
                                div().text_xs().text_color(theme.muted_foreground).child(
                                    "Capture shows the page because the element was missing.",
                                ),
                            )
                        }),
                )
            })
            .when(
                matches!(note.status, NoteStatus::Answered | NoteStatus::Resolved),
                |card| card.child(self.reviewed_note_actions(note, cx)),
            )
            .when_some(
                edit.filter(|edit| edit.kind == EditorKind::Reply),
                |card, edit| card.child(self.reply_editor(note, edit, cx)),
            )
    }
}

fn show_returned_slot(carried_round: Option<u64>, available: bool, cached: bool) -> bool {
    carried_round.is_none() || !available || cached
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

fn thumbnail(
    label: &'static str,
    image: Option<&AnswerImage>,
    height: f32,
    loading: bool,
    id: &str,
    target: CaptureTarget,
    cx: &mut Context<Shell>,
) -> impl IntoElement {
    let slot = div()
        .flex()
        .flex_col()
        .flex_grow(1.)
        .min_w_0()
        .gap_1()
        .child(label);
    let Some(image) = image else {
        return slot
            .child(if loading {
                "Loading…"
            } else {
                "Capture unavailable"
            })
            .into_any_element();
    };
    // The PNG's IHDR dimensions reserve space without decoding offscreen images.
    let ratio = match super::viewer::dimensions(&image.png) {
        Ok((width, height)) => width as f32 / height as f32,
        Err(message) => return slot.child(message).into_any_element(),
    };
    let focus = image.focus.clone();
    let image = image.image.clone();
    let id = id.to_owned();
    let key_id = id.clone();
    let selector = match target {
        CaptureTarget::Pinned => format!("note-before-{id}"),
        CaptureTarget::Answer => format!("note-after-{id}"),
        CaptureTarget::Round(round) => format!("note-round-{id}-{round}"),
        CaptureTarget::Pick { pick, round } => {
            format!("note-pick-{id}-{pick}-{}", round.unwrap_or_default())
        }
    };
    let slot = slot
        .id(SharedString::from(selector.clone()))
        .role(gpui::Role::Button)
        .accessibility_id(SharedString::from(selector.clone()))
        .aria_label(format!("View {label} capture"))
        .debug_selector(move || selector.clone())
        .track_focus(&focus)
        .cursor_pointer()
        .rounded_sm()
        .focus_visible(|s| s.bg(theme::SURFACE_3))
        .hover(|s| s.text_color(theme::FG))
        .on_key_down(
            cx.listener(move |shell, key: &gpui::KeyDownEvent, window, cx| {
                if matches!(key.keystroke.key.as_str(), "enter" | "space") {
                    cx.stop_propagation();
                    shell.open_capture(&key_id, target, window, cx);
                }
            }),
        )
        .on_click(cx.listener(move |shell, _, window, cx| {
            cx.stop_propagation();
            shell.open_capture(&id, target, window, cx);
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
                element.layout_as_root(bounds.size.map(gpui::AvailableSpace::Definite), window, cx);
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

impl Shell {
    fn open_capture(
        &mut self,
        id: &str,
        target: CaptureTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(note) = self
            .notes_frame()
            .notes()
            .items()
            .iter()
            .find(|note| note.note == id)
        else {
            return;
        };
        let ui = self.notes_ui();
        let notes = self.notes_frame().notes();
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
            Some(round) => ui.round_images.get(&(id.to_owned(), round)),
            None => ui.images.get(id).filter(|_| before == answered),
        };
        let images = [
            match before {
                Some(pick) => ui.picked.get(&(id.to_owned(), pick)),
                None => ui.pinned.get(id),
            },
            returned,
        ];
        let after = matches!(target, CaptureTarget::Answer | CaptureTarget::Round(_));
        let Some(origin) = images[usize::from(after)] else {
            return;
        };
        let comparison = match returned {
            Some(_) => notes.comparison(id, round),
            None => Err("Returned image unavailable"),
        };
        self.open_viewer(
            text.clone(),
            super::viewer::Captures::new(
                images.map(|image| image.map(|i| i.image.clone())),
                comparison,
            ),
            after,
            origin.focus.clone(),
            window,
            cx,
        );
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::super::{Shell, Update, sidebar, start_test_service};
    use crate::Frame;
    use clast_browser_sdk::{Client, Event};
    use gpui::TestAppContext;
    use tokio::sync::mpsc;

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
            tab: Some(clast_browser_sdk::Tab("t1".into())),
            conn: Some(1),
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
                        sidebar::tab_tooltip(claimed, notes.holder(&first), &"Page".into(), false),
                        tooltip
                    );
                    assert!(tabs.iter().any(|row| row.tab == second));
                    assert!(notes.holder(&second).is_none());
                })
                .unwrap();
        }
    }
}
