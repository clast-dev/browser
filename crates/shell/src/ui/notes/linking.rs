use gpui_component::checkbox::Checkbox;

use super::*;

pub(super) struct LinkChoice {
    start: String,
    selected: Vec<String>,
}

impl NotesView {
    fn link_candidate(&self, note: &Note) -> bool {
        self.shown_tab().is_some_and(|tab| tab.tab.0 == note.tab)
            && !self.frame.note_elsewhere(note)
            && matches!(note.status, NoteStatus::Open | NoteStatus::Acknowledged)
    }

    /// The person picks an element, and the page needs the keys.
    pub(super) fn picking(&self) -> bool {
        let notes = self.frame.notes();
        self.shown_tab()
            .is_some_and(|tab| notes.picker(&tab.tab).is_some())
    }

    fn can_start_link(&self, note: &Note) -> bool {
        self.link_candidate(note)
            && self.frame.notes().items().iter().any(|other| {
                other.note != note.note
                    && (other.group.is_none() || other.group != note.group)
                    && self.link_candidate(other)
            })
    }

    pub(super) fn prune_link_choice(&mut self) {
        let Some(mut choice) = self.link_choice.take() else {
            return;
        };
        // A refresh can put two chosen notes into the same group, or into
        // different groups. Keep the first group in the person's choice.
        let mut group_seen = false;
        choice.selected.retain(|id| {
            self.frame.notes().items().iter().any(|note| {
                note.note == *id
                    && self.link_candidate(note)
                    && (note.group.is_none() || !std::mem::replace(&mut group_seen, true))
            })
        });
        self.link_choice = Some(choice);
    }

    fn start_link(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.edit.is_some()
            || self.picking()
            || self.group_pending.is_some()
            || !self.facts.can_act
            || !self
                .frame
                .notes()
                .items()
                .iter()
                .any(|note| note.note == id && self.can_start_link(note))
        {
            return;
        }
        self.link_choice = Some(LinkChoice {
            start: id.to_owned(),
            selected: vec![id.to_owned()],
        });
        if let Some(scroll) = &self.facts.scroll {
            scroll.set_offset(point(px(0.), px(0.)));
        }
        self.group_error = None;
        self.focus_panel(cx);
        cx.notify();
    }

    /// The button that was used goes, so the panel gets the keys. A pick on
    /// the page keeps them when no button of the panel had them.
    fn focus_after_unlink(&mut self, window: &Window, cx: &mut Context<Self>) {
        let has_keys = |stop: &FocusHandle| stop.contains_focused(window, cx);
        let in_panel = self.stops.borrow().values().any(has_keys);
        if in_panel || !(self.pick_starts || self.picking()) {
            self.focus_panel(cx);
        }
    }

    /// The button that was used goes, and the keys stay in the panel.
    fn focus_panel(&mut self, cx: &mut Context<Self>) {
        let focus = self.link_focus.get_or_insert_with(|| cx.focus_handle());
        cx.emit(NotesEvent::FocusField(focus.clone()));
    }

    pub(crate) fn cancel_link(&mut self, cx: &mut Context<Self>) -> bool {
        if self.group_pending.is_some() || self.link_choice.take().is_none() {
            return false;
        }
        self.group_error = None;
        self.restore_link_focus = true;
        cx.notify();
        true
    }

    pub(crate) fn group_dispatched(&mut self, sent: bool, cx: &mut Context<Self>) {
        self.group_error = None;
        if sent {
            self.group_pending = Some(self.facts.shown.clone());
        }
        cx.notify();
    }

    pub(crate) fn finish_group(&mut self, error: Option<String>, cx: &mut Context<Self>) {
        let pending = self.group_pending.take();
        if pending.as_ref() == Some(&self.facts.shown) {
            if error.is_none() {
                self.restore_link_focus = self.link_choice.take().is_some();
            }
            self.group_error = error.map(sentence);
        }
        cx.notify();
    }

    pub(crate) fn end_group_request(&mut self, cx: &mut Context<Self>) {
        self.group_pending = None;
        self.cancel_link(cx);
    }

    fn confirm_link(&mut self, cx: &mut Context<Self>) {
        self.prune_link_choice();
        let Some(choice) = &self.link_choice else {
            return;
        };
        if choice.selected.len() < 2 || self.group_pending.is_some() || !self.facts.can_act {
            return;
        }
        let open = choice
            .selected
            .iter()
            .find(|id| **id == choice.start)
            .unwrap_or(&choice.selected[0]);
        self.act(
            NotesAction::Link {
                notes: choice.selected.clone(),
                open: open.clone(),
            },
            cx,
        );
    }

    pub(super) fn link_bar(&self, choice: &LinkChoice, cx: &mut Context<Self>) -> Div {
        let count = choice.selected.len();
        let label = format!("{count} selected");
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_x_2()
            .gap_y_1()
            .px_3()
            .py_2()
            .text_xs()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(wrapping_label().child("Choose notes to answer together"))
            .child(
                div()
                    .id("notes-link-count")
                    .accessibility_id("notes-link-count")
                    .role(gpui::Role::Label)
                    .aria_label(label.clone())
                    .text_color(cx.theme().muted_foreground)
                    .child(label),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(
                        Button::new("notes-link-cancel")
                            .accessibility_id("notes-link-cancel")
                            .debug_selector(|| "notes-link-cancel".into())
                            .small()
                            .ghost()
                            .label("Cancel")
                            .disabled(self.group_pending.is_some())
                            .on_click(cx.listener(|view, _, _, cx| {
                                view.cancel_link(cx);
                            })),
                    )
                    .child(
                        Button::new("notes-link-confirm")
                            .accessibility_id("notes-link-confirm")
                            .debug_selector(|| "notes-link-confirm".into())
                            .small()
                            .label(match count {
                                0 | 1 => "Link notes".to_owned(),
                                count => format!("Link {count} notes"),
                            })
                            .disabled(
                                count < 2 || self.group_pending.is_some() || !self.facts.can_act,
                            )
                            .on_click(cx.listener(|view, _, _, cx| view.confirm_link(cx))),
                    ),
            )
    }

    pub(super) fn group_actions(
        &self,
        note: &Note,
        grouped: bool,
        cx: &mut Context<Self>,
    ) -> Vec<Button> {
        let id = note.note.clone();
        let blocked = self.edit.is_some() || self.group_pending.is_some() || !self.facts.can_act;
        let actions = [
            self.can_start_link(note)
                .then(|| ("link", "Link…".to_owned())),
            grouped.then(|| ("unlink", format!("Unlink {id}"))),
        ];
        actions
            .into_iter()
            .flatten()
            .map(|(action, label)| {
                let button = SharedString::from(format!("note-{action}-{id}"));
                let id = id.clone();
                self.button(button, cx)
                    .small()
                    .ghost()
                    .when(action == "link", |button| {
                        button.accessibility_label(format!("Link {id}…"))
                    })
                    .label(label)
                    .disabled(blocked || (action == "link" && self.picking()))
                    .on_click(cx.listener(move |view, _, window, cx| {
                        cx.stop_propagation();
                        if action == "link" {
                            view.start_link(&id, cx);
                        } else {
                            view.focus_after_unlink(window, cx);
                            view.act(NotesAction::Unlink(id.clone()), cx);
                        }
                    }))
            })
            .collect()
    }

    fn another_group_selected(&self, note: &Note, choice: &LinkChoice) -> bool {
        note.group.is_some()
            && self.frame.notes().items().iter().any(|other| {
                other.group.is_some()
                    && other.group != note.group
                    && choice.selected.contains(&other.note)
            })
    }

    fn toggle_link(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(choice) = &self.link_choice else {
            return;
        };
        if self.group_pending.is_some() || !self.facts.can_act {
            return;
        }
        if !self.frame.notes().items().iter().any(|note| {
            note.note == id
                && self.link_candidate(note)
                && !self.another_group_selected(note, choice)
        }) {
            return;
        }
        let choice = self.link_choice.as_mut().expect("choosing notes");
        if let Some(index) = choice.selected.iter().position(|selected| selected == id) {
            choice.selected.remove(index);
        } else {
            choice.selected.push(id.to_owned());
        }
        cx.notify();
    }

    pub(super) fn link_card(
        &self,
        shown: &Note,
        members: &[&Note],
        choice: &LinkChoice,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let candidate = members
            .iter()
            .copied()
            .find(|note| choice.selected.contains(&note.note))
            .or_else(|| self.link_candidate(shown).then_some(shown))
            .or_else(|| {
                members
                    .iter()
                    .copied()
                    .find(|note| self.link_candidate(note))
            });
        let checked = candidate.is_some_and(|note| choice.selected.contains(&note.note));
        let reason = candidate
            .filter(|note| self.another_group_selected(note, choice))
            .map(|_| "Only one group can be chosen.");
        let shown = candidate.unwrap_or(shown);
        let theme = cx.theme().clone();
        let card = format!("note-card-{}", shown.note);
        let disabled = reason.is_some() || self.group_pending.is_some() || !self.facts.can_act;
        let toggle = candidate
            .filter(|_| !disabled)
            .map(|note| note.note.clone());
        let button = candidate.map(|note| {
            let id = note.note.clone();
            let selector = SharedString::from(format!("note-choose-{id}"));
            let label = link_label(note, members.len());
            // The checkbox keeps a focus of its own, inside this one.
            let around = self.stop(&selector, cx).tab_stop(false);
            div()
                .debug_selector(|| selector.to_string())
                .track_focus(&around)
                .relative()
                .child(self.follow(around))
                .child(
                    Checkbox::new(selector)
                        .small()
                        .checked(checked)
                        .disabled(disabled)
                        .accessibility_label(match reason {
                            Some(reason) => format!("{label}. {reason}"),
                            None => label,
                        })
                        .on_change(cx.listener(move |view, _, _, cx| {
                            cx.stop_propagation();
                            view.toggle_link(&id, cx);
                        })),
                )
        });
        div()
            .id(SharedString::from(format!("link-card-{}", shown.note)))
            .debug_selector(|| card)
            .flex_none()
            .flex()
            .flex_col()
            .gap_1()
            .px_3()
            .py_2()
            .border_1()
            .border_color(if checked {
                theme::INFO.into()
            } else {
                theme.border
            })
            .rounded_md()
            .when(candidate.is_none(), |card| card.opacity(0.5))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_x_2()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .children(button)
                    .child(div().font_semibold().child(shown.note.clone()))
                    .child(note_status(shown.status))
                    .when(!members.is_empty(), |row| {
                        row.child(format!("{} notes", members.len()))
                    }),
            )
            .when_some(toggle, |card, id| {
                card.cursor_pointer()
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.toggle_link(&id, cx);
                    }))
            })
            .child(wrapping_label().text_sm().child(shown.text.clone()))
            .children(element_label(shown).map(|element| {
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .truncate()
                    .child(element)
            }))
            .when_some(reason, |card, reason| {
                card.child(
                    wrapping_label()
                        .debug_selector(|| "notes-link-group-reason".into())
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(reason),
                )
            })
    }
}

/// What a note is on in a few words, such as "Save button".
fn element_label(note: &Note) -> Option<String> {
    let element = note.element.text.lines().next()?.trim();
    let element = element.strip_prefix("- ").unwrap_or(element);
    let named = element.split_once(" \"").and_then(|(role, name)| {
        let (name, _) = name.rsplit_once('"')?;
        Some(format!("{name} {role}"))
    });
    named.or_else(|| (!element.is_empty()).then(|| element.to_owned()))
}

/// A checkbox by itself, for who cannot see its card.
fn link_label(note: &Note, group: usize) -> String {
    let element = element_label(note).map(|element| format!(", {element}"));
    let group = (group > 1).then(|| format!(", group of {group} notes"));
    let (element, group) = (element.unwrap_or_default(), group.unwrap_or_default());
    format!("Link {}{element}{group}: {}", note.note, note.text)
}

/// A service's refusal starts in lower case, as part of a longer line.
fn sentence(error: String) -> String {
    let mut letters = error.chars();
    match letters.next() {
        Some(first) => first.to_uppercase().chain(letters).collect(),
        None => error,
    }
}
