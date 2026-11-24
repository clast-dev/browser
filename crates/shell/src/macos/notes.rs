use std::collections::HashMap;
use std::sync::Arc;

use clast_browser_sdk::{Note, NoteStatus, Tab};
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

use super::{Shell, sidebar};
use crate::{Action, Frame, NotesAction, PickerState};

#[derive(Default)]
pub(super) struct NotesUi {
    pub(super) visible: bool,
    editors: HashMap<String, Composer>,
    images: HashMap<String, AnswerImage>,
}

struct Composer {
    editor: Entity<TextareaState>,
    _events: Subscription,
}

struct AnswerImage {
    png: Arc<Vec<u8>>,
    image: Arc<Image>,
}

impl NotesUi {
    pub(super) fn sync(
        &mut self,
        previous: &Frame,
        next: &Frame,
        window: &mut Window,
        cx: &mut Context<Shell>,
    ) -> Option<FocusHandle> {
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
        for note in next.notes().items() {
            if let Some(png) = next.notes().capture(&note.note) {
                self.images
                    .entry(note.note.clone())
                    .or_insert_with(|| AnswerImage {
                        png: png.clone(),
                        image: Arc::new(Image::from_bytes(ImageFormat::Png, png.as_ref().clone())),
                    });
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
        let queued = notes
            .items()
            .iter()
            .filter(|note| note.status == NoteStatus::Draft)
            .count();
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
                                format!("Send ({queued})")
                            })
                            .disabled(!self.can_act() || queued == 0)
                            .on_click(cx.listener(|shell, _, _, cx| {
                                shell.send(Action::Notes(NotesAction::Send), cx);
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
                    .when(notes.items().is_empty(), |list| {
                        list.child(
                            div()
                                .text_sm()
                                .text_color(theme.muted_foreground)
                                .child("Use Pick element to leave a note."),
                        )
                    })
                    .children(notes.items().iter().map(|note| self.note_card(note, cx))),
            )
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

    fn note_card(&self, note: &Note, cx: &mut Context<Self>) -> gpui::Stateful<gpui::Div> {
        let status = match note.status {
            NoteStatus::Draft => "Queued",
            NoteStatus::Open | NoteStatus::Acknowledged => "Sent",
            NoteStatus::Answered => "Answered",
            NoteStatus::Resolved => "Resolved",
            _ => "Unknown",
        };
        let theme = cx.theme().clone();
        let id = note.note.clone();
        let resolved = note.status == NoteStatus::Resolved;
        div()
            .id(SharedString::from(format!("note-{id}")))
            .flex()
            .flex_col()
            .gap_2()
            .p_3()
            .border_1()
            .border_color(theme.border)
            .rounded_md()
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
                    .when(self.frame.notes().missing(note), |row| {
                        row.child(div().text_color(theme.danger).child("Element missing"))
                    }),
            )
            .child(div().text_sm().whitespace_normal().child(note.text.clone()))
            .when_some(note.answer.as_ref(), |card, answer| {
                card.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .pt_2()
                        .border_t_1()
                        .border_color(theme.border)
                        .child(div().text_xs().font_semibold().child("Agent answer"))
                        .child(
                            div()
                                .text_sm()
                                .whitespace_normal()
                                .child(answer.text.clone()),
                        )
                        .when_some(
                            self.notes
                                .images
                                .get(&id)
                                .map(|answer| answer.image.clone()),
                            |answer, image| {
                                answer.child(
                                    img(image)
                                        .w_full()
                                        .max_h(px(180.))
                                        .object_fit(ObjectFit::Contain)
                                        .rounded_sm(),
                                )
                            },
                        )
                        .when(answer.element_missing, |answer| {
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
                |card| {
                    card.child(
                        Button::new(SharedString::from(format!("note-status-{id}")))
                            .small()
                            .outline()
                            .label(if resolved { "Reopen" } else { "Resolve" })
                            .disabled(!self.can_act())
                            .on_click(cx.listener(move |shell, _, _, cx| {
                                let action = if resolved {
                                    NotesAction::Reopen(id.clone())
                                } else {
                                    NotesAction::Resolve(id.clone())
                                };
                                shell.send(Action::Notes(action), cx);
                            })),
                    )
                },
            )
    }
}
