use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use clast_browser_sdk::{
    Client, ErrorCode, Event, Note, NoteAnswer, NoteImage, NoteMarkers, NoteStatus, Result,
    Screenshot, Tab,
};
use tokio::task::JoinSet;
use tokio::time::{Interval, MissedTickBehavior};

use crate::Session;

#[derive(Debug)]
pub enum NotesAction {
    StartPick(Tab),
    CancelPick(Tab),
    Discard(Tab),
    Queue { tab: Tab, text: String },
    Send,
    Resolve(String),
    Reopen(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PickerState {
    Picking,
    Cancelling,
    Picked { reference: String, revision: u64 },
}

pub(super) struct MarkerSync {
    pub(super) tick: Interval,
    pub(super) jobs: JoinSet<MarkerUpdate>,
    unsupported: bool,
}

impl MarkerSync {
    pub(super) fn new() -> Self {
        let mut tick = tokio::time::interval(Duration::from_secs(2));
        tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        Self {
            tick,
            jobs: JoinSet::new(),
            unsupported: false,
        }
    }

    /// The workspace host may have been replaced; ask the new one again.
    pub(super) fn host_changed(&mut self) {
        self.unsupported = false;
    }
}

pub(super) struct MarkerUpdate {
    tab: Tab,
    ids: Vec<String>,
    reply: Result<NoteMarkers>,
}

enum PickerUpdate<'a> {
    Picked {
        tab: &'a str,
        reference: &'a str,
        revision: u64,
    },
    Cancelled(&'a str),
    Clear(&'a str),
    Lagged,
    Exited,
}

impl<'a> PickerUpdate<'a> {
    fn from_event(event: &'a Event) -> Option<Self> {
        Some(match event {
            Event::Picked {
                tab,
                r#ref,
                revision,
                ..
            } => Self::Picked {
                tab,
                reference: r#ref,
                revision: *revision,
            },
            Event::PickCancelled { tab } => Self::Cancelled(tab),
            Event::NavigationCommitted { tab, .. } | Event::TabClosed { tab } => Self::Clear(tab),
            Event::Lagged { .. } => Self::Lagged,
            Event::BrowserExited { .. } => Self::Exited,
            _ => return None,
        })
    }
}

#[derive(Clone, PartialEq)]
struct Capture {
    answer: NoteAnswer,
    png: Arc<Vec<u8>>,
}

#[derive(Clone, Default, PartialEq)]
pub struct NotesFrame {
    notes: Vec<Note>,
    picker: HashMap<String, PickerState>,
    missing: HashMap<String, HashSet<String>>,
    captures: HashMap<String, Capture>,
    unavailable: Option<String>,
}

impl std::fmt::Debug for NotesFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NotesFrame")
            .field("notes", &self.notes)
            .field("picker", &self.picker)
            .field("missing", &self.missing)
            .field("captures", &self.captures.keys())
            .field("unavailable", &self.unavailable)
            .finish()
    }
}

impl NotesFrame {
    pub fn items(&self) -> &[Note] {
        &self.notes
    }

    pub fn picker(&self, tab: &Tab) -> Option<&PickerState> {
        self.picker.get(&tab.0)
    }

    #[cfg(target_os = "macos")]
    pub(super) fn set_picker(&mut self, tab: Tab, state: Option<PickerState>) {
        match state {
            Some(state) => self.picker.insert(tab.0, state),
            None => self.picker.remove(&tab.0),
        };
    }

    pub fn capture(&self, id: &str) -> Option<&Arc<Vec<u8>>> {
        self.captures.get(id).map(|capture| &capture.png)
    }

    pub fn missing(&self, note: &Note) -> bool {
        self.missing.get(&note.tab).map_or_else(
            || {
                note.answer
                    .as_ref()
                    .is_some_and(|answer| answer.element_missing)
            },
            |missing| missing.contains(&note.note),
        )
    }

    pub fn unavailable(&self) -> Option<&str> {
        self.unavailable.as_deref()
    }

    fn marker_ids(&self, tab: &Tab) -> Vec<String> {
        self.notes
            .iter()
            .filter(|note| note.tab == tab.0 && note.status != NoteStatus::Resolved)
            .map(|note| note.note.clone())
            .collect()
    }

    pub(super) fn invalidate_capture(&mut self, note: &str) {
        self.captures.remove(note);
    }

    pub(super) fn closed(&mut self, tab: &str) {
        let missing: HashSet<_> = self
            .notes
            .iter()
            .filter(|note| note.tab == tab)
            .map(|note| note.note.clone())
            .collect();
        if missing.is_empty() {
            self.missing.remove(tab);
        } else {
            self.missing.insert(tab.to_owned(), missing);
        }
    }

    pub(super) fn apply_picker_event(&mut self, event: &Event) -> Vec<Tab> {
        let Some(update) = PickerUpdate::from_event(event) else {
            return Vec::new();
        };
        match update {
            PickerUpdate::Picked {
                tab,
                reference,
                revision,
            } => match self.picker.get(tab) {
                Some(PickerState::Picking) => {
                    self.picker.insert(
                        tab.to_owned(),
                        PickerState::Picked {
                            reference: reference.to_owned(),
                            revision,
                        },
                    );
                }
                Some(PickerState::Cancelling) => {
                    self.picker.remove(tab);
                }
                _ => {}
            },
            PickerUpdate::Cancelled(tab) => {
                if matches!(
                    self.picker.get(tab),
                    Some(PickerState::Picking | PickerState::Cancelling)
                ) {
                    self.picker.remove(tab);
                }
            }
            PickerUpdate::Clear(tab) => {
                self.picker.remove(tab);
            }
            PickerUpdate::Lagged => {
                // A finished pick keeps its composer; create_note rejects a
                // stale revision. Only pending picks are cancelled.
                let pending = self
                    .picker
                    .iter()
                    .filter(|(_, state)| {
                        matches!(state, PickerState::Picking | PickerState::Cancelling)
                    })
                    .map(|(tab, _)| Tab(tab.clone()))
                    .collect();
                self.picker
                    .retain(|_, state| matches!(state, PickerState::Picked { .. }));
                return pending;
            }
            PickerUpdate::Exited => self.picker.clear(),
        }
        Vec::new()
    }
}

impl Session {
    pub(super) async fn act_on_notes(&mut self, action: NotesAction) -> Result<()> {
        match action {
            NotesAction::StartPick(tab) => {
                if self.frame.notes.picker(&tab).is_none() {
                    self.requests.pick_start(&tab).await?;
                    self.frame.notes.picker.insert(tab.0, PickerState::Picking);
                }
                return Ok(());
            }
            NotesAction::CancelPick(tab) => {
                if self.frame.notes.picker(&tab) == Some(&PickerState::Picking) {
                    self.requests.pick_cancel(&tab).await?;
                    self.frame
                        .notes
                        .picker
                        .insert(tab.0, PickerState::Cancelling);
                }
                return Ok(());
            }
            NotesAction::Discard(tab) => {
                if matches!(
                    self.frame.notes.picker(&tab),
                    Some(PickerState::Picked { .. })
                ) {
                    self.frame.notes.picker.remove(&tab.0);
                }
                return Ok(());
            }
            NotesAction::Queue { tab, text } => {
                let Some(PickerState::Picked {
                    reference,
                    revision,
                }) = self.frame.notes.picker(&tab)
                else {
                    return Ok(());
                };
                self.requests
                    .create_note(&tab, reference, *revision, &text, false)
                    .await?;
                self.frame.notes.picker.remove(&tab.0);
            }
            NotesAction::Send => {
                self.requests.send_notes().await?;
            }
            NotesAction::Resolve(id) => {
                self.requests.resolve_note(&id).await?;
            }
            NotesAction::Reopen(id) => {
                self.requests.reopen_note(&id).await?;
            }
        }
        self.refresh_notes().await;
        self.schedule_markers();
        Ok(())
    }

    pub(super) async fn refresh_notes(&mut self) {
        match self.read_notes().await {
            Ok(()) => self.frame.notes.unavailable = None,
            Err(error) => self.frame.notes.unavailable = Some(error.to_string()),
        }
    }

    async fn read_notes(&mut self) -> Result<()> {
        let notes = &mut self.frame.notes;
        // The SDK flag includes the person's drafts in the workspace list.
        notes.notes = self.requests.list_notes(true).await?;
        notes.captures.retain(|id, capture| {
            notes
                .notes
                .iter()
                .any(|note| note.note == *id && note.answer.as_ref() == Some(&capture.answer))
        });
        for note in &notes.notes {
            if let Some(answer) = &note.answer
                && !notes.captures.contains_key(&note.note)
            {
                // One missing capture must not hide the list; the next
                // refresh retries it.
                let Ok(Screenshot { png, .. }) = self
                    .requests
                    .note_image(&note.note, NoteImage::Answer)
                    .await
                else {
                    continue;
                };
                notes.captures.insert(
                    note.note.clone(),
                    Capture {
                        answer: answer.clone(),
                        png: Arc::new(png),
                    },
                );
            }
        }
        Ok(())
    }

    pub(super) fn schedule_markers(&mut self) {
        if self.markers.unsupported || !self.markers.jobs.is_empty() {
            return;
        }
        let Some(tab) = self
            .frame
            .active()
            .filter(|tab| !tab.loading)
            .map(|tab| tab.tab.clone())
        else {
            return;
        };
        let ids = self.frame.notes.marker_ids(&tab);
        if ids.is_empty() && !self.frame.notes.missing.contains_key(&tab.0) {
            return;
        }
        let socket = self.endpoint.socket.clone();
        let token = self.token.clone();
        self.markers.jobs.spawn(async move {
            // A marker snapshot can wait behind navigation in the host's
            // queue. Keep the session's request connection available.
            let reply = async {
                let mut client = Client::connect(socket, &token).await?;
                client.set_note_markers(&tab, &ids).await
            }
            .await;
            MarkerUpdate { tab, ids, reply }
        });
    }

    pub(super) fn finish_markers(&mut self, update: MarkerUpdate) -> bool {
        let MarkerUpdate { tab, ids, reply } = update;
        let notes = &mut self.frame.notes;
        if !self.frame.tabs.iter().any(|open| open.tab == tab) {
            return false;
        }
        let current = notes.marker_ids(&tab);
        match reply {
            Ok(result) if ids != current => {
                // The completed request may have placed markers for a note
                // resolved in the meantime, drawn or hidden offscreen with a
                // live anchor. The next refresh clears them.
                if (!result.drawn.is_empty() || !result.hidden.is_empty()) && current.is_empty() {
                    notes.missing.entry(tab.0).or_default();
                }
            }
            Ok(result) => {
                if ids.is_empty() {
                    return notes.missing.remove(&tab.0).is_some();
                } else {
                    let missing = result.missing.into_iter().collect();
                    if notes.missing.get(&tab.0) != Some(&missing) {
                        notes.missing.insert(tab.0.clone(), missing);
                        return true;
                    }
                }
            }
            Err(error) if error.code() == Some(ErrorCode::Unsupported) => {
                self.markers.unsupported = true;
            }
            Err(_) => {}
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use clast_browser_sdk::Bounds;

    use super::*;

    #[test]
    fn picked_updates_keep_their_tab_and_lag_discards_pending_picks() {
        let mut state = NotesFrame::default();
        for tab in ["t1", "t2", "t3"] {
            state.picker.insert(tab.into(), PickerState::Picking);
        }
        state.apply_picker_event(&Event::Picked {
            tab: "t1".into(),
            r#ref: "e42".into(),
            revision: 7,
            bounds: Bounds {
                x: 0.,
                y: 0.,
                width: 10.,
                height: 10.,
            },
        });
        assert_eq!(
            state.picker(&Tab("t1".into())),
            Some(&PickerState::Picked {
                reference: "e42".into(),
                revision: 7
            })
        );
        assert_eq!(state.picker(&Tab("t2".into())), Some(&PickerState::Picking));
        state.apply_picker_event(&Event::PickCancelled { tab: "t2".into() });
        assert!(state.picker(&Tab("t2".into())).is_none());
        assert_eq!(
            state.apply_picker_event(&Event::Lagged { missed: Some(4) }),
            [Tab("t3".into())]
        );
        let kept = PickerState::Picked {
            reference: "e42".into(),
            revision: 7,
        };
        assert_eq!(
            state.picker.len(),
            1,
            "only the finished pick survives a lag"
        );
        assert_eq!(state.picker(&Tab("t1".into())), Some(&kept));
        state.apply_picker_event(&Event::Picked {
            tab: "t1".into(),
            r#ref: "e43".into(),
            revision: 7,
            bounds: Bounds {
                x: 0.,
                y: 0.,
                width: 10.,
                height: 10.,
            },
        });
        assert_eq!(
            state.picker(&Tab("t1".into())),
            Some(&kept),
            "an old result cannot replace the kept pick"
        );
        assert!(
            state.picker(&Tab("t3".into())).is_none(),
            "an old result cannot revive a cleared pick"
        );
    }
}
