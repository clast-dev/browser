use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use clast_browser_sdk::{
    Client, ErrorCode, Event, Note, NoteAnswer, NoteImage, NoteMarkers, NoteStatus, Result,
    Screenshot, Tab,
};
use tokio::task::JoinSet;
use tokio::time::Instant;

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

const RETRY_FIRST: Duration = Duration::from_secs(2);
const RETRY_MAX: Duration = Duration::from_secs(60);

/// Note markers on the active tab, synced only when something they depend
/// on changed: navigation, a finished load, a note, the active tab or the
/// host. Each sync takes a DOM snapshot, so an idle page is never polled.
pub(super) struct MarkerSync {
    /// Reused between syncs; a sync that lost its connection drops it.
    client: Option<Client>,
    pub(super) jobs: JoinSet<MarkerUpdate>,
    /// A change arrived that no finished sync has seen yet.
    dirty: bool,
    failures: u32,
    retry_at: Option<Instant>,
    /// Tabs showing a last look; a marker snapshot would wake them.
    asleep: HashSet<String>,
    unsupported: bool,
}

impl MarkerSync {
    pub(super) fn new() -> Self {
        Self {
            client: None,
            jobs: JoinSet::new(),
            dirty: false,
            failures: 0,
            retry_at: None,
            asleep: HashSet::new(),
            unsupported: false,
        }
    }

    /// The workspace host may have been replaced; ask the new one again.
    pub(super) fn host_changed(&mut self) {
        self.unsupported = false;
    }

    fn changed(&mut self) {
        self.dirty = true;
    }

    /// Whether a sync may start now. A pending retry waits out its backoff,
    /// even if more changes arrive meanwhile.
    fn ready(&self) -> bool {
        self.dirty && !self.unsupported && self.jobs.is_empty() && self.retry_at.is_none()
    }

    /// When a failed sync may run again, if one is waiting.
    pub(super) fn retry_at(&self) -> Option<Instant> {
        self.retry_at.filter(|_| self.dirty && self.jobs.is_empty())
    }

    pub(super) fn retry_due(&mut self) {
        self.retry_at = None;
    }

    fn succeeded(&mut self) {
        self.failures = 0;
    }

    fn failed(&mut self, now: Instant) {
        let delay = RETRY_FIRST.saturating_mul(1 << self.failures.min(5));
        self.failures = self.failures.saturating_add(1);
        self.retry_at = Some(now + delay.min(RETRY_MAX));
        self.dirty = true;
    }

    pub(super) fn set_asleep(&mut self, tab: &Tab, asleep: bool) {
        if asleep {
            self.asleep.insert(tab.0.clone());
        } else if self.asleep.remove(&tab.0) {
            self.dirty = true;
        }
    }
}

pub(super) struct MarkerUpdate {
    tab: Tab,
    ids: Vec<String>,
    client: Option<Client>,
    reply: Result<NoteMarkers>,
}

/// Answer images fetched off the request connection. A connection error
/// ends the batch and is shown; the next note refresh tries again.
pub(super) struct CaptureUpdate {
    captures: Vec<(String, u64, Capture)>,
    error: Option<clast_browser_sdk::Error>,
}

pub(super) struct CaptureFetch {
    pub(super) jobs: JoinSet<CaptureUpdate>,
    /// Notes listed again while a batch ran; fetch once it finishes.
    stale: bool,
}

impl CaptureFetch {
    pub(super) fn new() -> Self {
        Self {
            jobs: JoinSet::new(),
            stale: false,
        }
    }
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
    /// Bumped when a note's image is invalidated, so a batch fetched
    /// before cannot restore the old image under an identical answer.
    capture_epochs: HashMap<String, u64>,
    unavailable: Option<String>,
    images_unavailable: Option<String>,
}

impl std::fmt::Debug for NotesFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NotesFrame")
            .field("notes", &self.notes)
            .field("picker", &self.picker)
            .field("missing", &self.missing)
            .field("captures", &self.captures.keys())
            .field("unavailable", &self.unavailable)
            .field("images_unavailable", &self.images_unavailable)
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
        self.unavailable
            .as_deref()
            .or(self.images_unavailable.as_deref())
    }

    /// Answers whose image is not cached yet, with their invalidation epoch.
    fn uncaptured(&self) -> Vec<(String, NoteAnswer, u64)> {
        self.notes
            .iter()
            .filter(|note| !self.captures.contains_key(&note.note))
            .filter_map(|note| {
                let answer = note.answer.clone()?;
                Some((note.note.clone(), answer, self.capture_epoch(&note.note)))
            })
            .collect()
    }

    fn capture_epoch(&self, note: &str) -> u64 {
        self.capture_epochs.get(note).copied().unwrap_or_default()
    }

    /// Keeps a fetched image only while its note still has that answer and
    /// was not invalidated after the fetch started.
    fn accept_capture(&mut self, id: String, epoch: u64, capture: Capture) {
        let current = self
            .notes
            .iter()
            .any(|note| note.note == id && note.answer.as_ref() == Some(&capture.answer));
        if current && self.capture_epoch(&id) == epoch {
            self.captures.insert(id, capture);
        }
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
        *self.capture_epochs.entry(note.to_owned()).or_default() += 1;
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
                // Pinned with a screenshot of the element (#822), so the
                // agent sees what was picked. Only an element the engine
                // cannot capture (hidden, zero-sized, or no screenshots at
                // all) is pinned without one; every other error surfaces.
                let pinned = self
                    .requests
                    .create_note(&tab, reference, *revision, &text, true)
                    .await;
                match pinned {
                    Err(e)
                        if matches!(
                            e.code(),
                            Some(ErrorCode::NotInteractable | ErrorCode::Unsupported)
                        ) =>
                    {
                        self.requests
                            .create_note(&tab, reference, *revision, &text, false)
                            .await?;
                    }
                    pinned => {
                        pinned?;
                    }
                }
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
        Ok(())
    }

    /// Re-read the note list. Answer images and markers follow in the
    /// background, so the request connection is free again right away.
    pub(super) async fn refresh_notes(&mut self) {
        match self.read_notes().await {
            Ok(()) => self.frame.notes.unavailable = None,
            Err(error) => self.frame.notes.unavailable = Some(error.to_string()),
        }
        self.fetch_captures();
        self.schedule_markers();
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
        Ok(())
    }

    fn fetch_captures(&mut self) {
        if !self.captures.jobs.is_empty() {
            self.captures.stale = true;
            return;
        }
        self.captures.stale = false;
        let wanted = self.frame.notes.uncaptured();
        if wanted.is_empty() {
            return;
        }
        let socket = self.endpoint.socket.clone();
        let token = self.token.clone();
        self.captures.jobs.spawn(async move {
            let mut update = CaptureUpdate {
                captures: Vec::new(),
                error: None,
            };
            let mut client = match Client::connect(socket, &token).await {
                Ok(client) => client,
                Err(error) => {
                    update.error = Some(error);
                    return update;
                }
            };
            for (id, answer, epoch) in wanted {
                match client.note_image(&id, NoteImage::Answer).await {
                    Ok(Screenshot { png, .. }) => update.captures.push((
                        id,
                        epoch,
                        Capture {
                            answer,
                            png: Arc::new(png),
                        },
                    )),
                    // One image the service cannot give does not hide the
                    // others; the next refresh asks again.
                    Err(clast_browser_sdk::Error::Service(_)) => {}
                    Err(error) => {
                        update.error = Some(error);
                        break;
                    }
                }
            }
            update
        });
    }

    /// Keep the images whose answer is still current. Returns whether the
    /// frame changed.
    pub(super) fn finish_captures(&mut self, update: Option<CaptureUpdate>) -> bool {
        let notes = &mut self.frame.notes;
        let before = (notes.captures.len(), notes.images_unavailable.clone());
        match update {
            Some(CaptureUpdate { captures, error }) => {
                for (id, epoch, capture) in captures {
                    notes.accept_capture(id, epoch, capture);
                }
                notes.images_unavailable =
                    error.map(|error| format!("Answer images are unavailable: {error}"));
            }
            None => {
                notes.images_unavailable = Some("Answer images are unavailable.".into());
            }
        }
        let changed = before != (notes.captures.len(), notes.images_unavailable.clone());
        if self.captures.stale {
            self.fetch_captures();
        }
        changed
    }

    /// Record a change markers depend on and sync if nothing holds it back.
    pub(super) fn schedule_markers(&mut self) {
        self.markers.changed();
        self.start_markers();
    }

    pub(super) fn start_markers(&mut self) {
        if !self.markers.ready() {
            return;
        }
        // A loading or sleeping tab keeps the change; its finished load or
        // wake starts the sync.
        let Some(tab) = self
            .frame
            .active()
            .filter(|tab| !tab.loading && !self.markers.asleep.contains(&tab.tab.0))
            .map(|tab| tab.tab.clone())
        else {
            return;
        };
        self.markers.dirty = false;
        let ids = self.frame.notes.marker_ids(&tab);
        if ids.is_empty() && !self.frame.notes.missing.contains_key(&tab.0) {
            return;
        }
        let socket = self.endpoint.socket.clone();
        let token = self.token.clone();
        let client = self.markers.client.take();
        self.markers.jobs.spawn(async move {
            // A marker snapshot can wait behind navigation in the host's
            // queue. Keep the session's request connection available.
            let mut client = match client {
                Some(client) => client,
                None => match Client::connect(socket, &token).await {
                    Ok(client) => client,
                    Err(error) => {
                        return MarkerUpdate {
                            tab,
                            ids,
                            client: None,
                            reply: Err(error),
                        };
                    }
                },
            };
            let reply = client.set_note_markers(&tab, &ids).await;
            // A service error leaves the connection usable.
            let client = match &reply {
                Ok(_) | Err(clast_browser_sdk::Error::Service(_)) => Some(client),
                Err(_) => None,
            };
            MarkerUpdate {
                tab,
                ids,
                client,
                reply,
            }
        });
    }

    pub(super) fn finish_markers(&mut self, update: Option<MarkerUpdate>) -> bool {
        let Some(MarkerUpdate {
            tab,
            ids,
            client,
            reply,
        }) = update
        else {
            // The task panicked: treat it as a failed sync.
            self.markers.failed(Instant::now());
            return false;
        };
        self.markers.client = client;
        let notes = &mut self.frame.notes;
        if !self.frame.tabs.iter().any(|open| open.tab == tab) {
            // The closed tab's sync says nothing about the next one.
            self.markers.succeeded();
            return false;
        }
        let current = notes.marker_ids(&tab);
        match reply {
            Ok(result) if ids != current => {
                self.markers.succeeded();
                // The completed request may have placed markers for a note
                // resolved in the meantime, drawn or hidden offscreen with a
                // live anchor. The change that altered the ids already asked
                // for the sync that clears them.
                if (!result.drawn.is_empty() || !result.hidden.is_empty()) && current.is_empty() {
                    notes.missing.entry(tab.0).or_default();
                }
            }
            Ok(result) => {
                self.markers.succeeded();
                if ids.is_empty() {
                    return notes.missing.remove(&tab.0).is_some();
                }
                let missing = result.missing.into_iter().collect();
                if notes.missing.get(&tab.0) != Some(&missing) {
                    notes.missing.insert(tab.0.clone(), missing);
                    return true;
                }
            }
            Err(error) if error.code() == Some(ErrorCode::Unsupported) => {
                self.markers.unsupported = true;
            }
            Err(_) => self.markers.failed(Instant::now()),
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use clast_browser_sdk::Bounds;

    use super::*;

    #[test]
    fn markers_sync_only_after_a_change() {
        let mut sync = MarkerSync::new();
        assert!(!sync.ready(), "an idle page has nothing to sync");
        sync.changed();
        assert!(sync.ready());
        // start_markers clears the flag when it starts a sync.
        sync.dirty = false;
        sync.succeeded();
        assert!(!sync.ready(), "a finished sync is not repeated");
        assert_eq!(sync.retry_at(), None, "no timer waits on an idle page");
    }

    #[test]
    fn failed_marker_syncs_back_off_and_reset_on_success() {
        let mut sync = MarkerSync::new();
        let now = Instant::now();
        let mut delays = Vec::new();
        for _ in 0..8 {
            sync.failed(now);
            assert!(!sync.ready(), "a failed sync waits out its backoff");
            delays.push(sync.retry_at().unwrap() - now);
            sync.retry_due();
            assert!(sync.ready(), "the change is retried once the delay passed");
        }
        let secs: Vec<_> = delays.iter().map(Duration::as_secs).collect();
        assert_eq!(secs, [2, 4, 8, 16, 32, 60, 60, 60]);

        sync.changed();
        sync.failed(now);
        sync.changed();
        assert!(!sync.ready(), "a new change does not cut the backoff short");

        sync.retry_due();
        sync.dirty = false;
        sync.succeeded();
        sync.failed(now);
        assert_eq!(sync.retry_at(), Some(now + RETRY_FIRST));
    }

    #[test]
    fn an_image_fetched_before_an_invalidation_is_not_kept() {
        let answer = NoteAnswer {
            text: "Confirmed".into(),
            url: "https://example.com/".into(),
            revision: 3,
            element_missing: false,
        };
        let note = Note {
            note: "n1".into(),
            tab: "t1".into(),
            url: "https://example.com/".into(),
            revision: 3,
            r#ref: "e1".into(),
            element: clast_browser_sdk::Untrusted {
                origin: "https://example.com".into(),
                nonce: "n".into(),
                text: "- button \"Confirm\"".into(),
            },
            text: "Check it".into(),
            status: NoteStatus::Answered,
            screenshot: false,
            answer: Some(answer.clone()),
        };
        let mut frame = NotesFrame {
            notes: vec![note],
            ..NotesFrame::default()
        };
        let capture = |byte| Capture {
            answer: answer.clone(),
            png: Arc::new(vec![byte]),
        };
        let [(_, _, old_epoch)] = frame.uncaptured()[..] else {
            panic!("one answer without an image");
        };

        // Re-answered with identical text while the old batch still ran.
        frame.invalidate_capture("n1");
        let [(_, _, new_epoch)] = frame.uncaptured()[..] else {
            panic!("the invalidated image is fetched again");
        };
        frame.accept_capture("n1".into(), old_epoch, capture(1));
        assert!(
            frame.capture("n1").is_none(),
            "the old batch's image is dropped"
        );
        assert_eq!(
            frame.uncaptured().len(),
            1,
            "and the new one is still wanted"
        );

        frame.accept_capture("n1".into(), new_epoch, capture(2));
        assert_eq!(frame.capture("n1").map(|png| png[0]), Some(2));
    }

    #[test]
    fn a_sleeping_tab_waits_for_its_wake() {
        let mut sync = MarkerSync::new();
        let tab = Tab("t1".into());
        sync.set_asleep(&tab, true);
        assert!(sync.asleep.contains("t1"));
        sync.set_asleep(&tab, false);
        assert!(sync.ready(), "a woken tab syncs its markers again");
    }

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
