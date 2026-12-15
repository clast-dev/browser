use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use clast_browser_sdk::{Note, NoteRound, NoteStatus, Tab};
use gpui::{
    AppContext as _, Context, Entity, FocusHandle, Focusable as _, Image, ImageFormat, ObjectFit,
    SharedString, StyledImage as _, Subscription, Window, div, img, prelude::*, px,
};
use gpui_component::{
    ActiveTheme as _, Disableable as _, Placement, Selectable as _, Sizable as _, StyledExt as _,
    button::{Button, ButtonVariants as _},
    input::{InputEvent, Textarea, TextareaState},
};
use gpui_kit_assets::IconName;

use super::{Shell, focus_chrome, sidebar, theme};
use crate::notes::RoundCapture;
use crate::{Action, Frame, NotesAction, PickerState};

#[derive(Default)]
pub(super) struct NotesUi {
    pub(super) visible: bool,
    /// The Other tabs group is expanded; it starts collapsed.
    others: bool,
    editors: HashMap<String, Composer>,
    // An answer may be replaced while its capture is open.
    capture_focus: HashMap<String, [FocusHandle; 2]>,
    edit: Option<NoteEdit>,
    images: HashMap<String, AnswerImage>,
    /// Originals stay cached across answer changes.
    pinned: HashMap<String, AnswerImage>,
    history_open: HashSet<String>,
    round_images: HashMap<(String, u64), AnswerImage>,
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

    pub(super) fn sync(
        &mut self,
        previous: &Frame,
        next: &Frame,
        window: &mut Window,
        cx: &mut Context<Shell>,
    ) -> Option<FocusHandle> {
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
        self.editors.retain(|id, _| {
            matches!(
                next.notes().picker(&Tab(id.clone())),
                Some(PickerState::Picked { .. })
            )
        });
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
        for entry in next.tabs() {
            let tab = &entry.tab;
            if matches!(next.notes().picker(tab), Some(PickerState::Picked { .. })) {
                self.editors.entry(tab.0.clone()).or_insert_with(|| {
                    let editor =
                        cx.new(|cx| TextareaState::new(window, cx).placeholder("Write a note…"));
                    let tab = tab.clone();
                    let events =
                        cx.subscribe_in(&editor, window, move |shell, editor, event, _, cx| {
                            if matches!(
                                event,
                                InputEvent::PressEnter {
                                    secondary: true,
                                    shift: false
                                }
                            ) {
                                shell.queue_note(&tab, editor, cx);
                            }
                        });
                    Composer {
                        editor,
                        _events: events,
                    }
                });
            }
        }
        let active = &next.active()?.tab;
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
        let editor = self.editors.get(&active.0)?;
        if previous.active().is_some_and(|tab| &tab.tab == active)
            && matches!(
                previous.notes().picker(active),
                Some(PickerState::Picked { .. })
            )
        {
            return None;
        }
        self.visible = true;
        Some(editor.editor.focus_handle(cx))
    }
}

impl Shell {
    pub(super) fn picker_button(&self, cx: &mut Context<Self>) -> Button {
        if let Some(watch) = &self.watching {
            return self.clip_picker(watch, cx);
        }
        let active = self.frame.active().map(|tab| tab.tab.clone());
        let picker = active
            .as_ref()
            .and_then(|tab| self.frame.notes().picker(tab));
        let picking = matches!(picker, Some(PickerState::Picking | PickerState::Cancelling));
        let (picker_label, tooltip) = if picking {
            ("Cancel pick", "Cancel pick (Escape)")
        } else {
            ("Pick element", "Pick element")
        };
        Button::new("pick-element")
            .ghost()
            .size(px(sidebar::TOOLBAR_BUTTON))
            .icon(IconName::SquareMousePointer)
            .selected(picking)
            .tooltip(tooltip)
            .tooltip_placement(Placement::Bottom)
            .accessibility_label(picker_label)
            .flex_shrink_0()
            .disabled(
                !self.can_act()
                    || active.is_none()
                    || matches!(
                        picker,
                        Some(PickerState::Picked { .. } | PickerState::Cancelling)
                    ),
            )
            .on_click(cx.listener(|shell, _, window, cx| {
                let Some(tab) = shell.frame.active().map(|tab| tab.tab.clone()) else {
                    return;
                };
                match shell.frame.notes().picker(&tab) {
                    None => {
                        if shell.send(Action::Notes(NotesAction::StartPick(tab)), cx) {
                            shell.focus_page(window, cx);
                        }
                    }
                    Some(PickerState::Picking) => {
                        shell.send(Action::Notes(NotesAction::CancelPick(tab)), cx);
                    }
                    _ => {}
                }
            }))
    }

    pub(super) fn notes_button(&self, cx: &mut Context<Self>) -> Button {
        let label = if self.notes.visible {
            "Hide notes"
        } else {
            "Show notes"
        };
        Button::new("toggle-notes")
            .ghost()
            .size(px(sidebar::TOOLBAR_BUTTON))
            .icon(IconName::StickyNote)
            .selected(self.notes.visible)
            .tooltip(label)
            .tooltip_placement(Placement::Bottom)
            .accessibility_label(label)
            .flex_shrink_0()
            .on_click(cx.listener(|shell, _, _, cx| {
                shell.notes.visible = !shell.notes.visible;
                cx.notify();
            }))
    }

    pub(super) fn notes_panel(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let notes = self.frame.notes();
        let active = self.frame.active().map(|entry| {
            let title = if entry.title.is_empty() {
                entry.url.clone()
            } else {
                entry.title.clone()
            };
            (entry.tab.clone(), title)
        });
        let (on_tab, others) = notes.split(active.as_ref().map(|(tab, _)| tab));
        let queued = active.as_ref().map_or(0, |(tab, _)| notes.drafts_on(tab));
        let editing_draft = self.notes.edit.as_ref().is_some_and(|edit| {
            on_tab
                .iter()
                .any(|note| note.note == edit.note && note.status == NoteStatus::Draft)
        });
        let send_tab = active.as_ref().map(|(tab, _)| tab.clone());
        let theme = cx.theme().clone();
        let composer = self.frame.active().and_then(|entry| {
            self.notes
                .editors
                .get(&entry.tab.0)
                .map(|composer| (entry.tab.clone(), composer.editor.clone()))
        });
        div()
            .id("notes-panel")
            .w(px(320.))
            .max_w(gpui::relative(0.42))
            .flex_shrink_0()
            .flex()
            .flex_col()
            .border_l_1()
            .border_color(theme.border)
            .child(
                div()
                    .flex()
                    .justify_between()
                    .items_center()
                    .p_3()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(div().font_semibold().child("Notes"))
                    .child(
                        Button::new("send-notes")
                            .small()
                            .label(if queued == 0 {
                                "Send".to_owned()
                            } else {
                                format!("Send {queued} from this tab")
                            })
                            .disabled(!self.can_act() || queued == 0 || editing_draft)
                            .on_click(cx.listener(move |shell, _, _, cx| {
                                if let Some(tab) = send_tab.clone() {
                                    shell.send(Action::Notes(NotesAction::Send(tab)), cx);
                                }
                            })),
                    ),
            )
            .when_some(composer, |panel, (tab, editor)| {
                panel.child(self.note_composer(tab, editor, cx))
            })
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
                                .child("Use Pick element to leave a note."),
                        )
                    })
                    .children(on_tab.into_iter().map(|note| self.note_card(note, cx)))
                    .when(!others.is_empty(), |list| {
                        list.child(self.other_tabs_header(others.len(), cx)).when(
                            self.notes.others,
                            |list| {
                                list.children(
                                    others.into_iter().map(|note| self.note_card(note, cx)),
                                )
                            },
                        )
                    }),
            )
    }

    fn other_tabs_header(&self, count: usize, cx: &mut Context<Self>) -> impl IntoElement {
        let open = self.notes.others;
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
                shell.notes.others = !shell.notes.others;
                cx.notify();
            }))
    }

    fn note_composer(
        &self,
        tab: Tab,
        editor: Entity<TextareaState>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let discard = tab.clone();
        div()
            .id("note-composer")
            .p_3()
            .flex()
            .flex_col()
            .gap_2()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                div()
                    .text_sm()
                    .font_semibold()
                    .child("Note on selected element"),
            )
            .child(self.record_button(tab.clone(), cx))
            .child(
                Textarea::new(&editor)
                    .accessibility_id("note-text")
                    .aria_label("Note text")
                    .h(px(76.))
                    .w_full(),
            )
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(
                        Button::new("queue-note")
                            .small()
                            .primary()
                            .label("Queue note")
                            .disabled(!self.can_act())
                            .on_click(cx.listener(move |shell, _, _, cx| {
                                shell.queue_note(&tab, &editor, cx);
                            })),
                    )
                    .child(
                        Button::new("cancel-note")
                            .small()
                            .ghost()
                            .label("Cancel")
                            .on_click(cx.listener(move |shell, _, _, cx| {
                                shell
                                    .send(Action::Notes(NotesAction::Discard(discard.clone())), cx);
                            })),
                    ),
            )
    }

    fn queue_note(&mut self, tab: &Tab, editor: &Entity<TextareaState>, cx: &mut Context<Self>) {
        let text = editor.read(cx).value().trim().to_owned();
        if !text.is_empty() {
            self.send(
                Action::Notes(NotesAction::Queue {
                    tab: tab.clone(),
                    text,
                }),
                cx,
            );
        }
    }

    fn begin_note_edit(
        &mut self,
        id: &str,
        kind: EditorKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.notes.edit.is_some() || !self.can_act() {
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
        self.page_should_have_focus = false;
        self.focus_page_on_mount = false;
        focus_chrome(window);
        editor.focus_handle(cx).focus(window, cx);
        self.notes.edit = Some(NoteEdit {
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
        let Some(edit) = self.notes.edit.as_ref().filter(|edit| !edit.pending) else {
            return;
        };
        let text = edit.input.editor.read(cx).value().trim().to_owned();
        if text.is_empty() {
            return;
        }
        let action = match (follow_up, edit.kind) {
            (true, _) => NotesAction::FollowUp {
                note: edit.note.clone(),
                text,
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
            },
        };
        if self.send(Action::Notes(action), cx)
            && let Some(edit) = &mut self.notes.edit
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
        let disabled =
            !self.can_act() || edit.pending || edit.input.editor.read(cx).value().trim().is_empty();
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                Textarea::new(&edit.input.editor)
                    .accessibility_id("note-reply-text")
                    .aria_label("Reply text")
                    .readonly(edit.pending)
                    .h(px(76.))
                    .w_full(),
            )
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
                                .disabled(disabled)
                                .on_click(cx.listener(|shell, _, _, cx| {
                                    shell.submit_note_edit(false, cx);
                                })),
                        )
                    })
                    .child(
                        Button::new("note-reply-new")
                            .accessibility_id("note-reply-new")
                            .small()
                            .outline()
                            .label("New note")
                            .tooltip("Save the reply as a linked private draft")
                            .disabled(disabled)
                            .on_click(cx.listener(|shell, _, _, cx| {
                                shell.submit_note_edit(true, cx);
                            })),
                    )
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

    fn cancel_note_edit(&mut self, cx: &mut Context<Self>) {
        if self.notes.edit.as_ref().is_some_and(|edit| !edit.pending) {
            self.notes.edit = None;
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
                    .h(px(76.))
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
        let opened = self.notes.history_open.contains(&id);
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
                            shell.notes.history_open.remove(&id);
                        } else {
                            shell.notes.history_open.insert(id.clone());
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
        let image = self.notes.round_images.get(&(id.clone(), number));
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
                            shell.send(
                                Action::Notes(NotesAction::LoadRoundCapture {
                                    note: id.clone(),
                                    round: number,
                                }),
                                cx,
                            );
                        })),
                )
            })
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
                                .notes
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
                        shell.send(Action::Notes(action), cx);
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
                        .disabled(!self.can_act() || self.notes.edit.is_some())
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
        let edit = self.notes.edit.as_ref().filter(|edit| edit.note == id);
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
                        if open.is_some()
                            && !closed
                            && shell.frame.active().is_none_or(|active| active.tab != tab)
                        {
                            shell.send(Action::Select(tab.clone()), cx);
                        }
                        shell.send(Action::Notes(NotesAction::Open(open.clone())), cx);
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
                                .disabled(!self.can_act() || self.notes.edit.is_some())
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
                                .disabled(!self.can_act())
                                .on_click(cx.listener(move |shell, _, _, cx| {
                                    // The card around it opens the note on click.
                                    cx.stop_propagation();
                                    let action = NotesAction::GoToPage(go_to.clone());
                                    shell.send(Action::Notes(action), cx);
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
                        self.notes.pinned.get(&id),
                        height,
                        note.screenshot && loading,
                        &id,
                        CaptureTarget::Pinned,
                        cx,
                    ))
                    .when_some(
                        note.answer.as_ref().filter(|answer| {
                            show_returned_slot(
                                carried_round,
                                answer.screenshot,
                                self.notes.images.contains_key(&id),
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
                                self.notes.images.get(&id),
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
        .max_h(px(height)),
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
            .frame
            .notes()
            .items()
            .iter()
            .find(|note| note.note == id)
        else {
            return;
        };
        let (text, returned) = match target {
            CaptureTarget::Pinned | CaptureTarget::Answer => {
                (&note.text, self.notes.images.get(id))
            }
            CaptureTarget::Round(round) => {
                let Some(entry) = note.history.iter().find(|entry| entry.round == round) else {
                    return;
                };
                (
                    &entry.text,
                    self.notes.round_images.get(&(id.to_owned(), round)),
                )
            }
        };
        let after = !matches!(target, CaptureTarget::Pinned);
        let images = [self.notes.pinned.get(id), returned];
        let Some(origin) = images[usize::from(after)] else {
            return;
        };
        self.open_viewer(
            text.clone(),
            super::viewer::Captures::new(
                images.map(|image| image.map(|i| i.image.clone())),
                self.frame.notes().comparison(
                    id,
                    match target {
                        CaptureTarget::Round(round) => Some(round),
                        _ => None,
                    },
                ),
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
            frame.replace_tabs(agent.list_tabs().await.unwrap());
            let claims = agent.note_claims("Example agent").await.unwrap();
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
                    let other = tabs.iter().find(|row| row.tab == second).unwrap();
                    assert_eq!(claimed.notes_holder.as_deref(), holder);
                    assert_eq!(
                        sidebar::tab_tooltip(claimed, &"Page".into(), false),
                        tooltip
                    );
                    assert!(other.notes_holder.is_none());
                })
                .unwrap();
        }
    }
}
