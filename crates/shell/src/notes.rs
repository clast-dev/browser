use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use clast_browser_kit::tabs::Load;
use clast_browser_sdk::{
    Client, Error, ErrorCode, Event, MarkerOutline, Note, NoteAnswer, NoteCapture, NoteImage,
    NoteMarkers, NotePick, NoteStatus, Result, Screenshot, Tab, TabSummary,
};
use tokio::time::Instant;
use tokio::{sync::mpsc, task::JoinSet};

use crate::Session;

#[derive(Clone, Debug)]
pub enum NotesAction {
    Annotate(Tab),
    UndoMove(Tab),
    StartPick(Tab),
    CancelPick(Tab),
    Discard(Tab),
    Queue {
        tab: Tab,
        text: String,
    },
    /// Sends the tab's drafts; other tabs' drafts stay queued (#955).
    Send(Tab),
    Edit {
        note: String,
        request_revision: u64,
        text: String,
    },
    EditGroup {
        members: Vec<(String, u64)>,
        text: String,
    },
    Reply {
        note: String,
        request_revision: u64,
        text: String,
        /// Its [`Repick::picked`].
        pick: Option<u64>,
    },
    FollowUp {
        note: String,
        text: String,
        pick: Option<u64>,
    },
    /// Pick an element of the note's tab for the reply being written.
    PickAgain {
        note: String,
        tab: Tab,
    },
    /// The reply being written goes without a new pick.
    DropPick,
    LoadHistoryPicks(String),
    LoadRoundCapture {
        note: String,
        round: u64,
    },
    Resolve(String),
    Reopen(String),
    Link {
        notes: Vec<String>,
        open: String,
    },
    Unlink(String),
    /// A sent note that no agent has goes to those the tab has now.
    SendAgain(String),
    /// Show a note's element: scroll to it and outline it while the note
    /// stays open. `None` closes the open note.
    Open(Option<String>),
    /// Navigate the note's tab back to the page it was pinned on and open
    /// the note there (#950).
    GoToPage(String),
}

impl NotesAction {
    /// It starts a pick, which needs the person's pointer on the page.
    pub(crate) fn picks(&self) -> bool {
        matches!(self, Self::Annotate(_) | Self::PickAgain { .. })
    }

    pub(crate) fn submits_edit(&self) -> bool {
        matches!(
            self,
            Self::Edit { .. } | Self::EditGroup { .. } | Self::Reply { .. } | Self::FollowUp { .. }
        )
    }

    pub(crate) fn changes_group(&self) -> bool {
        matches!(self, Self::Link { .. } | Self::Unlink(_))
    }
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
    /// The open note whose element still needs scrolling into view; kept
    /// until a sync that asked for it succeeds.
    reveal: Option<String>,
    /// Tabs whose last sync drew an outline, so their next one must clear it.
    outlined: HashSet<String>,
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
            reveal: None,
            outlined: HashSet::new(),
        }
    }

    /// The workspace host may have been replaced; ask the new one again.
    pub(super) fn host_changed(&mut self) {
        self.unsupported = false;
    }

    fn changed(&mut self) {
        self.dirty = true;
    }

    /// A sync with an outline marks the tab at once; only a successful sync
    /// without one clears the mark, so a failed clear is retried.
    fn outline_sent(&mut self, tab: &str, outlined: bool) {
        if outlined {
            self.outlined.insert(tab.to_owned());
        }
    }

    fn outline_applied(&mut self, tab: &str, outlined: bool, ok: bool) {
        if ok && !outlined {
            self.outlined.remove(tab);
        }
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
    /// The note this sync scrolled into view, if it asked to.
    revealed: Option<String>,
    /// Whether this sync drew an outline.
    outlined: bool,
    client: Option<Client>,
    reply: Result<NoteMarkers>,
}

/// Note images fetched off the request connection. A connection error
/// ends the batch and is shown; the next note refresh tries again.
#[derive(Default)]
pub(super) struct CaptureUpdate {
    pinned: Vec<(String, CaptureImage)>,
    picked: Vec<((String, u64), CaptureImage)>,
    captures: Vec<(String, u64, Capture)>,
    rounds: Vec<(String, u64, CaptureImage)>,
    error: Option<clast_browser_sdk::Error>,
}

#[derive(Debug)]
enum CurrentCapture {
    Pinned(String),
    Answer(String, NoteAnswer, u64),
}

pub(super) struct CaptureFetch {
    pub(super) jobs: JoinSet<CaptureUpdate>,
    pub(super) visible: mpsc::UnboundedReceiver<CaptureUpdate>,
    visible_tx: mpsc::UnboundedSender<CaptureUpdate>,
    /// Notes listed again while a batch ran; fetch once it finishes.
    stale: bool,
    requested_rounds: Vec<(String, u64)>,
    fetching_rounds: Vec<(String, u64)>,
}

impl CaptureFetch {
    pub(super) fn new() -> Self {
        let (visible_tx, visible) = mpsc::unbounded_channel();
        Self {
            jobs: JoinSet::new(),
            visible,
            visible_tx,
            stale: false,
            requested_rounds: Vec::new(),
            fetching_rounds: Vec::new(),
        }
    }
}

enum PickerUpdate<'a> {
    Picked {
        tab: &'a str,
        reference: &'a str,
        revision: u64,
        extend: bool,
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
                extend,
                ..
            } => Self::Picked {
                tab,
                reference: r#ref,
                revision: *revision,
                extend: *extend,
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
    image: CaptureImage,
}

#[derive(Clone, PartialEq)]
pub(crate) struct CaptureImage {
    png: Arc<Vec<u8>>,
    metadata: Option<NoteCapture>,
}

impl From<Screenshot> for CaptureImage {
    fn from(shot: Screenshot) -> Self {
        Self {
            png: Arc::new(shot.png),
            metadata: shot.note_capture,
        }
    }
}

#[derive(Clone, PartialEq)]
pub(crate) enum RoundCapture {
    Loading,
    Unavailable,
    Ready(CaptureImage),
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct TargetBox {
    reference: String,
    revision: u64,
    pub(crate) bounds: clast_browser_sdk::Bounds,
    pub(crate) in_row: bool,
    /// [`Annotation::scrolls`] at the click that picked it.
    scrolls: u64,
}

pub(super) fn composer_header(selected: usize) -> String {
    if selected > 1 {
        format!("{selected} elements")
    } else {
        "Shift-click adds more".into()
    }
}

/// The element the person picks again for the reply they are writing. Only
/// they and the service know of it until the reply is sent.
#[derive(Clone, PartialEq)]
pub struct Repick {
    pub note: String,
    tab: Tab,
    /// The next pick on the tab is for the reply.
    pub picking: bool,
    pub picked: Option<NotePick>,
    /// Why there is no picture of the last one. An earlier pick stays.
    pub error: Option<String>,
    /// The last one ended without an element, as with Escape in the page.
    pub missed: bool,
}

#[derive(Clone, Copy, Default, PartialEq)]
enum MovePicker {
    #[default]
    Idle,
    Armed,
    // The recording and the pick's terminal event can finish in either order.
    #[cfg(target_os = "macos")]
    Pausing,
    #[cfg(target_os = "macos")]
    Recording,
    #[cfg(target_os = "macos")]
    AwaitingPickEnd,
}

#[derive(Clone, Default, PartialEq)]
pub(super) struct Annotation {
    picker: MovePicker,
    pub(super) picks: u64,
    selections: Vec<Vec<TargetBox>>,
    queued: Option<QueuedGroup>,
    /// How often the person scrolled a watched page, which does not report
    /// where its elements went.
    scrolls: u64,
    /// [`Self::scrolls`] at the last click.
    clicked: u64,
}

#[derive(Clone, PartialEq)]
struct QueuedGroup {
    first: Option<String>,
    text: String,
    references: HashSet<String>,
}

impl Annotation {
    fn selection(&self) -> &[TargetBox] {
        self.selections.last().map_or(&[], Vec::as_slice)
    }

    fn picked(&mut self, target: TargetBox, extend: bool) {
        self.pick_ended();
        self.picks += 1;
        if self
            .selection()
            .last()
            .is_some_and(|last| last.revision != target.revision)
        {
            self.selections.clear();
            self.queued = None;
        }
        if self
            .queued
            .as_ref()
            .is_some_and(|group| group.references.contains(&target.reference))
        {
            return;
        }
        let selection = self.selection();
        let selected = selection
            .iter()
            .position(|old| old.reference == target.reference);
        let mut next = selection.to_vec();
        match selected {
            Some(index) if extend && selection.len() > 1 => {
                next.remove(index);
            }
            Some(index) => {
                // Refresh geometry, but keep the selection and its undo step.
                self.selections.last_mut().unwrap()[index] = target;
                return;
            }
            None => {
                if !extend {
                    next.pop();
                }
                next.push(target);
            }
        }
        self.selections.push(next);
    }

    fn picker_state(&self) -> PickerState {
        self.selection()
            .last()
            .map_or(PickerState::Picking, |target| PickerState::Picked {
                reference: target.reference.clone(),
                revision: target.revision,
            })
    }

    fn next_draft<'a>(
        &'a self,
        text: &'a str,
    ) -> Option<(&'a TargetBox, Option<&'a str>, &'a str)> {
        let target = self.selection().first()?;
        Some(match &self.queued {
            Some(group) => (target, group.first.as_deref(), &group.text),
            None => (target, None, text),
        })
    }

    fn drafted(&mut self, note: String, text: &str) {
        self.selections.drain(..self.selections.len() - 1);
        let target = self.selections[0].remove(0);
        let group = self.queued.get_or_insert_with(|| QueuedGroup {
            first: None,
            text: text.to_owned(),
            references: HashSet::new(),
        });
        group.first.get_or_insert(note);
        group.references.insert(target.reference);
    }

    fn add_refused(&self, mut error: clast_browser_sdk::Error) -> clast_browser_sdk::Error {
        if let (Some(group), clast_browser_sdk::Error::Service(error)) = (&self.queued, &mut error)
        {
            let added = group.references.len();
            error.message = format!(
                "Added {added} of {} elements. {}",
                added + self.selection().len(),
                error.message
            );
        }
        error
    }

    fn restarts_group(&mut self, code: Option<ErrorCode>) -> bool {
        matches!(code, Some(ErrorCode::NoteState | ErrorCode::UnknownNote))
            && self
                .queued
                .as_mut()
                .is_some_and(|group| group.first.take().is_some())
    }

    async fn queue(&mut self, client: &mut Client, tab: &Tab, text: &str) -> Result<()> {
        while let Some((target, first, words)) = self.next_draft(text) {
            let saved = create_draft(
                client,
                tab,
                first,
                &target.reference,
                target.revision,
                words,
            )
            .await;
            match saved {
                Ok(note) => self.drafted(note, text),
                Err(error) if self.restarts_group(error.code()) => {}
                Err(error) => return Err(self.add_refused(error)),
            }
        }
        Ok(())
    }

    fn armed(&self) -> bool {
        self.picker == MovePicker::Armed
    }

    fn pick_ended(&mut self) {
        self.picker = match self.picker {
            #[cfg(target_os = "macos")]
            MovePicker::Pausing | MovePicker::Recording => MovePicker::Recording,
            _ => MovePicker::Idle,
        };
    }

    #[cfg(target_os = "macos")]
    pub(super) fn recording_finished(&mut self) {
        self.picker = match self.picker {
            MovePicker::Pausing => MovePicker::AwaitingPickEnd,
            MovePicker::Recording => MovePicker::Idle,
            other => other,
        };
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
impl Annotation {
    pub(super) fn moves(&self) -> usize {
        self.selections.len().saturating_sub(1)
    }

    pub(super) fn selected(&self) -> usize {
        self.selection().len()
    }

    pub(super) fn partly_added(&self) -> bool {
        self.queued.is_some()
    }
}

#[derive(Clone, Default, PartialEq)]
pub struct NotesFrame {
    pub(super) annotations: HashMap<String, Annotation>,
    notes: Vec<Note>,
    picker: HashMap<String, PickerState>,
    missing: HashMap<String, HashSet<String>>,
    together: HashMap<String, Vec<Vec<String>>>,
    captures: HashMap<String, Capture>,
    /// Bumped when a note's image is invalidated, so a batch fetched
    /// before cannot restore the old image under an identical answer.
    capture_epochs: HashMap<String, u64>,
    unavailable: Option<String>,
    images_unavailable: Option<String>,
    pub(crate) loading_images: bool,
    /// The note whose element is shown and outlined ([`NotesAction::Open`]).
    opened: Option<String>,
    group_selection: HashMap<String, String>,
    /// The immutable original, independent of later answers.
    pinned: HashMap<String, CaptureImage>,
    round_captures: HashMap<String, HashMap<u64, RoundCapture>>,
    history_requested: HashSet<String>,
    repick: Option<Repick>,
    /// What was picked again for a request, by note and pick.
    picked: HashMap<(String, u64), CaptureImage>,
    /// Who claimed each tab's notes. A claim can arrive before its tab's
    /// `tab_opened` (Codex on #839).
    holders: HashMap<String, String>,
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
            .field("opened", &self.opened)
            .field("holders", &self.holders)
            .finish()
    }
}

/// Whether the tab must not sleep: its notes point into the page.
#[cfg(any(target_os = "macos", test))]
pub(super) fn has_open_note(notes: &[Note], tab: &Tab) -> bool {
    notes
        .iter()
        .any(|note| note.tab == tab.0 && note.status != NoteStatus::Resolved)
}

impl NotesFrame {
    #[cfg(all(test, any(target_os = "macos", target_os = "linux", windows)))]
    pub(crate) fn for_panel_test(notes: Vec<Note>, pin: Option<(String, Vec<u8>)>) -> Self {
        Self {
            notes,
            pinned: pin
                .into_iter()
                .map(|(id, png)| {
                    (
                        id,
                        CaptureImage {
                            png: Arc::new(png),
                            metadata: None,
                        },
                    )
                })
                .collect(),
            ..Self::default()
        }
    }

    /// The list could not be read.
    #[cfg(all(test, target_os = "macos"))]
    pub(crate) fn unread_for_test() -> Self {
        Self {
            unavailable: Some("The service did not answer.".into()),
            ..Self::default()
        }
    }

    /// Answers the pinned notes with captures that line up with the first.
    #[cfg(all(test, any(target_os = "linux", windows)))]
    pub(crate) fn answer_for_test(&mut self) {
        let metadata = NoteCapture {
            target: clast_browser_sdk::NoteCaptureTarget::Element("e1".into()),
            geometry: Some(clast_browser_sdk::CaptureGeometry {
                viewport: [800., 400.],
                crop: [0., 0., 2., 1.],
                scale: 1.,
            }),
        };
        for (id, image) in &mut self.pinned {
            image.metadata = Some(metadata.clone());
            let answer = NoteAnswer {
                text: "Done".into(),
                url: "http://a.test/".into(),
                revision: 1,
                element_missing: false,
                screenshot: true,
                round: Some(1),
            };
            let note = self.notes.iter_mut().find(|note| note.note == *id);
            note.unwrap().answer = Some(answer.clone());
            let image = image.clone();
            self.captures.insert(id.clone(), Capture { answer, image });
        }
    }

    /// Adds a pick of the element at `bounds` on `tab`.
    #[cfg(all(test, any(target_os = "macos", target_os = "linux", windows)))]
    pub(crate) fn pick_for_test(
        &mut self,
        tab: &Tab,
        bounds: clast_browser_sdk::Bounds,
        extend: bool,
    ) {
        let annotation = self.annotations.entry(tab.0.clone()).or_default();
        let reference = format!("e{}", annotation.picks + 1);
        annotation.picked(
            TargetBox {
                reference: reference.clone(),
                revision: 1,
                bounds,
                in_row: false,
                scrolls: annotation.scrolls,
            },
            extend,
        );
        let state = PickerState::Picked {
            reference,
            revision: 1,
        };
        self.picker.insert(tab.0.clone(), state);
    }

    pub fn items(&self) -> &[Note] {
        &self.notes
    }

    fn keep_edit(&mut self, saved: Note) {
        if let Some(note) = self.notes.iter_mut().find(|note| note.note == saved.note) {
            *note = saved;
        } else {
            self.notes.push(saved);
        }
    }

    pub(crate) fn group_members<'a>(&'a self, note: &'a Note) -> impl Iterator<Item = &'a Note> {
        self.notes.iter().filter(move |member| {
            member.tab == note.tab && note.group.is_some() && member.group == note.group
        })
    }

    pub(crate) fn selected_member(&self, group: &str) -> Option<&str> {
        self.group_selection.get(group).map(String::as_str)
    }

    pub(crate) fn also_here(&self, note: &Note) -> impl Iterator<Item = &str> {
        self.together
            .get(&note.tab)
            .into_iter()
            .flatten()
            .find(|members| members.contains(&note.note))
            .into_iter()
            .flatten()
            .filter(move |id| **id != note.note && self.notes.iter().any(|note| &note.note == *id))
            .map(String::as_str)
    }

    pub(super) fn open(&mut self, id: Option<String>) {
        if let Some(id) = &id
            && let Some(group) = self
                .notes
                .iter()
                .find(|note| &note.note == id)
                .and_then(|note| note.group.as_ref())
        {
            self.group_selection.insert(group.clone(), id.clone());
        }
        self.opened = id;
    }

    #[cfg(all(test, any(target_os = "macos", target_os = "linux", windows)))]
    pub(crate) fn set_shared_notes_for_test(&mut self, tab: &str, members: &[&str]) {
        let members = members.iter().map(|id| (*id).into()).collect();
        self.together.insert(tab.to_owned(), vec![members]);
    }

    /// The agent that claimed the tab's notes, by the name it gave.
    pub fn holder(&self, tab: &Tab) -> Option<&str> {
        self.holders.get(&tab.0).map(String::as_str)
    }

    pub(super) fn apply_claim_event(&mut self, event: &Event) {
        match event {
            Event::NotesClaimed {
                tab,
                holder: Some(holder),
            } => {
                self.holders.insert(tab.clone(), holder.clone());
            }
            Event::NotesClaimed { tab, holder: None } | Event::TabClosed { tab } => {
                self.holders.remove(tab);
            }
            Event::BrowserExited { .. } => self.holders.clear(),
            _ => {}
        }
    }

    /// The service's list carries every holder.
    pub(super) fn list_claims(&mut self, listing: &[TabSummary]) {
        self.holders = listing
            .iter()
            .filter_map(|tab| Some((tab.tab.0.clone(), tab.notes_claimed_by.clone()?)))
            .collect();
    }

    /// The tab's notes, and every other tab's, each oldest first (#955).
    pub fn split(&self, tab: Option<&Tab>) -> (Vec<&Note>, Vec<&Note>) {
        self.notes
            .iter()
            .partition(|note| tab.is_some_and(|tab| note.tab == tab.0))
    }

    /// Drafts pinned on the tab, which its Send sends.
    pub fn drafts_on(&self, tab: &Tab) -> usize {
        self.notes
            .iter()
            .filter(|note| note.tab == tab.0 && note.status == NoteStatus::Draft)
            .count()
    }

    /// Whether the tab has no draft for sure: a list that could not be read
    /// does not tell.
    pub fn no_drafts_on(&self, tab: &Tab) -> bool {
        self.unavailable.is_none() && self.drafts_on(tab) == 0
    }

    pub fn picker(&self, tab: &Tab) -> Option<&PickerState> {
        self.picker.get(&tab.0)
    }

    /// The person scrolled the watched tab's page; true when that moved the
    /// target away from its known box.
    pub(crate) fn scrolled(&mut self, tab: &Tab) -> bool {
        let Some(annotation) = self.annotations.get_mut(&tab.0) else {
            return false;
        };
        annotation.scrolls += 1;
        let target = annotation.selection().last();
        target.is_some_and(|target| target.scrolls + 1 == annotation.scrolls)
    }

    /// The person clicked the watched tab's page to pick.
    pub(crate) fn clicked(&mut self, tab: &Tab) {
        if let Some(annotation) = self.annotations.get_mut(&tab.0) {
            annotation.clicked = annotation.scrolls;
        }
    }

    /// The page scrolled since the tab's target was picked.
    #[cfg(any(target_os = "macos", target_os = "linux", windows, test))]
    pub(crate) fn target_moved(&self, tab: &Tab) -> bool {
        self.annotations.get(&tab.0).is_some_and(|annotation| {
            let target = annotation.selection().last();
            target.is_some_and(|target| target.scrolls != annotation.scrolls)
        })
    }

    /// The next click on the tab's page picks an element.
    pub(crate) fn picking(&self, tab: &Tab) -> bool {
        (self.annotations.get(&tab.0).is_some_and(Annotation::armed) || self.repicks(&tab.0))
            && self.picker(tab) != Some(&PickerState::Cancelling)
    }

    pub(super) fn repicks(&self, tab: &str) -> bool {
        (self.repick.as_ref()).is_some_and(|repick| repick.picking && repick.tab.0 == tab)
    }

    /// The pick of the reply to `note` that is being written.
    pub fn repick(&self, note: &str) -> Option<&Repick> {
        self.repick.as_ref().filter(|repick| repick.note == note)
    }

    /// The PNG of what was picked again for a request of `note`.
    pub fn picked_capture(&self, note: &str, pick: u64) -> Option<&Arc<Vec<u8>>> {
        let image = self.picked.get(&(note.to_owned(), pick))?;
        Some(&image.png)
    }

    /// The picks of every listed request and of the reply being written.
    pub(crate) fn picks(&self) -> impl Iterator<Item = (&String, u64)> {
        self.list_picks(false)
    }

    fn list_picks(&self, on_request: bool) -> impl Iterator<Item = (&String, u64)> {
        let sent = self.notes.iter().flat_map(move |note| {
            let history = !on_request || self.history_requested.contains(&note.note);
            let earlier = note
                .history
                .iter()
                .filter(move |_| history)
                .map(|round| &round.pick);
            let picks = earlier.chain([&note.pick]).flatten();
            picks.map(move |pick| (&note.note, pick.pick))
        });
        let ours = self.repick.iter();
        sent.chain(ours.filter_map(|r| Some((&r.note, r.picked.as_ref()?.pick))))
    }

    /// The pick the answer of `round`, else the current answer, is about.
    #[cfg(any(target_os = "macos", target_os = "linux", windows, test))]
    pub(crate) fn answered_pick(&self, id: &str, round: Option<u64>) -> Option<u64> {
        let note = self.notes.iter().find(|note| note.note == id)?;
        // A reopened note still shows the answer of the round before.
        let round = round.or_else(|| note.answer.as_ref()?.round);
        let earlier = note.history.iter().find(|r| Some(r.round) == round);
        let pick = earlier.map_or(&note.pick, |earlier| &earlier.pick);
        pick.as_ref().map(|pick| pick.pick)
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows, test))]
    pub(crate) fn target(&self, tab: &Tab) -> Option<&TargetBox> {
        self.annotations.get(&tab.0)?.selection().last()
    }

    /// The connection that picked is gone, and its picks with it.
    #[cfg(any(target_os = "linux", windows))]
    pub(crate) fn end_picks(&mut self) {
        self.annotations.clear();
        self.picker.clear();
        self.repick = None;
    }

    fn arm_move(&mut self, tab: &Tab) {
        self.annotations.entry(tab.0.clone()).or_default().picker = MovePicker::Armed;
    }

    fn previous_selection(&self, tab: &Tab) -> Option<&[TargetBox]> {
        Some(
            self.annotations
                .get(&tab.0)?
                .selections
                .iter()
                .rev()
                .nth(1)?,
        )
    }

    fn undo_move(&mut self, tab: &Tab, revision: Option<u64>) {
        let Some(annotation) = self.annotations.get_mut(&tab.0) else {
            return;
        };
        if annotation.selections.len() < 2 {
            return;
        }
        annotation.selections.pop();
        if annotation
            .selection()
            .last()
            .is_some_and(|target| Some(target.revision) != revision)
        {
            annotation.selections.clear();
        }
        self.picker.insert(tab.0.clone(), annotation.picker_state());
    }

    pub fn capture(&self, id: &str) -> Option<&Arc<Vec<u8>>> {
        self.captures.get(id).map(|capture| &capture.image.png)
    }

    pub(crate) fn round_capture(&self, id: &str, round: u64) -> Option<&RoundCapture> {
        self.round_captures.get(id)?.get(&round)
    }

    pub fn archived_capture(&self, id: &str, round: u64) -> Option<&Arc<Vec<u8>>> {
        match self.round_capture(id, round)? {
            RoundCapture::Ready(image) => Some(&image.png),
            _ => None,
        }
    }

    /// The note whose element the tab shows outlined.
    pub fn opened(&self) -> Option<&str> {
        self.opened.as_deref()
    }

    /// The element's PNG from when the note was pinned.
    pub fn pinned_capture(&self, id: &str) -> Option<&Arc<Vec<u8>>> {
        self.pinned.get(id).map(|image| &image.png)
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows, test))]
    pub(crate) fn comparison(
        &self,
        id: &str,
        round: Option<u64>,
    ) -> std::result::Result<(), &'static str> {
        use clast_browser_sdk::NoteCaptureTarget;

        let before = match self.answered_pick(id, round) {
            Some(pick) => self.picked.get(&(id.to_owned(), pick)),
            None => self.pinned.get(id),
        };
        let before = before.ok_or("Original image unavailable")?;
        let after = if let Some(round) = round {
            let Some(RoundCapture::Ready(image)) = self.round_capture(id, round) else {
                return Err("Round image unavailable");
            };
            image
        } else {
            let current = self.captures.get(id).ok_or("Returned image unavailable")?;
            if current.answer.element_missing {
                return Err("Viewport fallback");
            }
            &current.image
        };
        let missing = "Missing capture geometry";
        let before = before.metadata.as_ref().ok_or(missing)?;
        let after = after.metadata.as_ref().ok_or(missing)?;
        if before.target == NoteCaptureTarget::Viewport
            || after.target == NoteCaptureTarget::Viewport
        {
            return Err("Viewport fallback");
        }
        if before.target != after.target {
            return Err("Different targets");
        }
        let before = before.geometry.ok_or(missing)?;
        let after = after.geometry.ok_or(missing)?;
        for geometry in [before, after] {
            let [x, y, width, height] = geometry.crop;
            let [vw, vh] = geometry.viewport;
            if !x.is_finite()
                || !y.is_finite()
                || ![vw, vh, width, height, geometry.scale]
                    .into_iter()
                    .all(|value| value.is_finite() && value > 0.0)
            {
                return Err(missing);
            }
        }
        if before.viewport != after.viewport {
            return Err("Different viewports");
        }
        if before.crop != after.crop {
            return Err("Different crops");
        }
        if before.scale != after.scale {
            return Err("Different scales");
        }
        Ok(())
    }

    /// What the tab's markers outline: the picked element while its note
    /// is written, otherwise the open note's element.
    fn outline(&self, tab: &Tab, reveal: Option<&str>) -> Option<MarkerOutline> {
        if let Some(PickerState::Picked {
            reference,
            revision,
        }) = self.picker(tab)
        {
            return Some(MarkerOutline::Picked {
                r#ref: reference.clone(),
                revision: *revision,
                others: self
                    .annotations
                    .get(&tab.0)
                    .map_or_else(Vec::new, |annotation| {
                        let selection = annotation.selection();
                        selection
                            .iter()
                            .take(selection.len().saturating_sub(1))
                            .map(|target| target.reference.clone())
                            .collect()
                    }),
            });
        }
        let opened = &self.opened_on(tab)?.note;
        Some(MarkerOutline::Note {
            note: opened.clone(),
            reveal: reveal == Some(opened.as_str()),
        })
    }

    /// The open note on this tab, even when it is resolved and so has no
    /// marker of its own otherwise.
    fn opened_on(&self, tab: &Tab) -> Option<&Note> {
        let opened = self.opened.as_ref()?;
        self.notes
            .iter()
            .find(|note| &note.note == opened && note.tab == tab.0)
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
                let answer = note.answer.as_ref()?.clone();
                if !answer.screenshot
                    || answer
                        .round
                        .zip(note.round)
                        .is_some_and(|(answer, current)| answer != current)
                {
                    return None;
                }
                Some((note.note.clone(), answer, self.capture_epoch(&note.note)))
            })
            .collect()
    }

    /// Ask for the open member's pair first, then the members shown in other cards.
    fn current_captures(&self) -> (Vec<CurrentCapture>, usize) {
        let mut shown_groups = HashSet::new();
        let mut ordered: Vec<_> = self
            .notes
            .iter()
            .map(|note| {
                let priority = if self.opened() == Some(note.note.as_str()) {
                    0
                } else if let Some(group) = &note.group {
                    let shown = self
                        .selected_member(group)
                        .map_or_else(|| shown_groups.insert(group), |id| id == note.note);
                    if shown { 1 } else { 2 }
                } else {
                    1
                };
                (priority, note)
            })
            .collect();
        ordered.sort_by_key(|(priority, _)| *priority);
        let mut answers: HashMap<_, _> = self
            .uncaptured()
            .into_iter()
            .map(|(id, answer, epoch)| (id, (answer, epoch)))
            .collect();
        let mut requests = Vec::new();
        let mut visible = 0;
        for (priority, note) in ordered {
            if note.screenshot && !self.pinned.contains_key(&note.note) {
                requests.push(CurrentCapture::Pinned(note.note.clone()));
            }
            if let Some((answer, epoch)) = answers.remove(&note.note) {
                requests.push(CurrentCapture::Answer(note.note.clone(), answer, epoch));
            }
            if priority < 2 {
                visible = requests.len();
            }
        }
        (requests, visible)
    }

    fn wanted_picks(&self) -> impl Iterator<Item = (String, u64)> {
        self.list_picks(true)
            .map(|(id, pick)| (id.clone(), pick))
            .filter(move |key| !self.picked.contains_key(key))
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

    pub(super) fn keep_captures(&mut self, update: CaptureUpdate) {
        for (key, image) in update.picked {
            if self.picks().any(|(id, pick)| *id == key.0 && pick == key.1) {
                self.picked.insert(key, image);
            }
        }
        for (id, image) in update.pinned {
            if self
                .notes
                .iter()
                .any(|note| note.note == id && note.screenshot)
            {
                self.pinned.insert(id, image);
            }
        }
        for (id, epoch, capture) in update.captures {
            self.accept_capture(id, epoch, capture);
        }
        for (id, round, png) in update.rounds {
            if let Some(captures) = self.round_captures.get_mut(&id) {
                captures.insert(round, RoundCapture::Ready(png));
            }
        }
    }

    /// Unresolved notes, plus the open note, so its missing state is kept.
    fn marker_ids(&self, tab: &Tab) -> Vec<String> {
        let opened = self.opened_on(tab).map(|note| &note.note);
        self.notes
            .iter()
            .filter(|note| {
                note.tab == tab.0
                    && (note.status != NoteStatus::Resolved || Some(&note.note) == opened)
            })
            .map(|note| note.note.clone())
            .collect()
    }

    pub(super) fn invalidate_capture(&mut self, note: &str) {
        self.captures.remove(note);
        *self.capture_epochs.entry(note.to_owned()).or_default() += 1;
    }

    pub(super) fn closed(&mut self, tab: &str) {
        self.together.remove(tab);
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
        if let PickerUpdate::Picked { tab, .. } | PickerUpdate::Cancelled(tab) = &update
            && let Some(annotation) = self.annotations.get_mut(*tab)
            && !annotation.armed()
        {
            // A click can win the race with cancel. Neither outcome moves
            // the draft or dismisses it while the page owns input.
            annotation.pick_ended();
            return Vec::new();
        }
        match update {
            PickerUpdate::Picked {
                tab,
                reference,
                revision,
                extend,
            } => match self.picker.get(tab) {
                Some(PickerState::Picking | PickerState::Picked { .. })
                    if self.picker.get(tab) == Some(&PickerState::Picking)
                        || self.annotations.get(tab).is_some_and(Annotation::armed) =>
                {
                    let state = if let Event::Picked { bounds, in_row, .. } = event
                        && let Some(annotation) = self.annotations.get_mut(tab)
                    {
                        annotation.picked(
                            TargetBox {
                                reference: reference.into(),
                                revision,
                                bounds: *bounds,
                                in_row: *in_row,
                                scrolls: annotation.clicked,
                            },
                            extend,
                        );
                        annotation.picker_state()
                    } else {
                        PickerState::Picked {
                            reference: reference.to_owned(),
                            revision,
                        }
                    };
                    self.picker.insert(tab.to_owned(), state);
                }
                Some(PickerState::Cancelling) => {
                    self.picker.remove(tab);
                }
                _ => {}
            },
            PickerUpdate::Cancelled(tab) => {
                if self.annotations.get(tab).is_some_and(Annotation::armed)
                    || matches!(
                        self.picker.get(tab),
                        Some(PickerState::Picking | PickerState::Cancelling)
                    )
                {
                    self.picker.remove(tab);
                }
            }
            // A page that leaves ends its pick, which says so itself. Heard
            // late, this can be of the page before the one that is picked on.
            PickerUpdate::Clear(tab)
                if matches!(event, Event::NavigationCommitted { .. })
                    && (self.repicks(tab)
                        || self.picker.get(tab) == Some(&PickerState::Cancelling)) => {}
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
                self.annotations
                    .retain(|tab, _| self.picker.contains_key(tab));
                return pending;
            }
            PickerUpdate::Exited => self.picker.clear(),
        }
        self.annotations
            .retain(|tab, _| self.picker.contains_key(tab));
        Vec::new()
    }

    /// The reply's pick ends without an element, and nobody asked this window
    /// to end it: the element or the page went, or the person pressed Escape
    /// in the page.
    pub(super) fn repick_missed(&self, event: &Event) -> bool {
        matches!(event, Event::PickCancelled { tab }
            if self.repicks(tab) && self.picker.get(tab) == Some(&PickerState::Picking))
    }

    /// Ends the reply's pick when the picker has.
    fn settle_repick(&mut self) {
        if let Some(repick) = &mut self.repick
            && !self.picker.contains_key(&repick.tab.0)
        {
            repick.picking = false;
        }
    }
}

async fn create_draft(
    client: &mut Client,
    tab: &Tab,
    first: Option<&str>,
    reference: &str,
    revision: u64,
    text: &str,
) -> Result<String> {
    let mut screenshot = true;
    loop {
        let saved = match first {
            Some(first) => {
                client
                    .notes()
                    .create_grouped_note(first, tab, reference, revision, text, screenshot)
                    .await
            }
            None => {
                client
                    .notes()
                    .create_note(tab, reference, revision, text, screenshot)
                    .await
            }
        };
        // A missing reply does not tell us whether the draft was saved.
        if !screenshot || !matches!(&saved, Err(clast_browser_sdk::Error::Service(_))) {
            return saved.map(|note| note.note);
        }
        screenshot = false;
    }
}

impl Session {
    /// Has the service capture what the person picked for their reply, before
    /// the window takes the focus from the page: a menu can close then.
    pub(super) async fn take_repick(&mut self, event: &Event, missed: bool) -> Result<()> {
        if let Some(repick) = &mut self.notes.repick {
            repick.missed |= missed;
        }
        let Event::Picked {
            tab,
            r#ref,
            revision,
            ..
        } = event
        else {
            self.notes.settle_repick();
            return Ok(());
        };
        let ours = self.notes.repicks(tab)
            && matches!(self.notes.picker.get(tab), Some(PickerState::Picked { .. }));
        if ours {
            self.notes.picker.remove(tab);
        }
        self.notes.settle_repick();
        if !ours {
            return Ok(());
        }
        let Some(Repick { note, tab, .. }) = self.notes.repick.clone() else {
            return Ok(());
        };
        let taken = async {
            let requests = self.tabs.requests();
            let picking = requests
                .notes()
                .pick_for_note(&note, &tab, r#ref, *revision);
            let pick = picking.await?;
            let shot = requests.notes().note_pick_image(&note, pick.pick).await?;
            Ok((pick, shot))
        };
        let taken = taken.await;
        let Some(repick) = &mut self.notes.repick else {
            return Ok(());
        };
        match taken {
            Ok((pick, shot)) => {
                if let Some(earlier) = repick.picked.replace(pick.clone()) {
                    self.notes.picked.remove(&(note.clone(), earlier.pick));
                }
                self.notes.picked.insert((note, pick.pick), shot.into());
                Ok(())
            }
            Err(clast_browser_sdk::Error::Service(error)) => {
                repick.error = Some(match error.code {
                    ErrorCode::StaleRef | ErrorCode::UnknownRef | ErrorCode::NotInteractable => {
                        "That element went away before its picture was taken.".into()
                    }
                    _ => format!("No picture was taken: {}", error.message),
                });
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    /// Ends the pick of the reply being written, and forgets its picture.
    async fn drop_repick(&mut self) -> Result<()> {
        let Some(repick) = self.notes.repick.take() else {
            return Ok(());
        };
        let requests = self.tabs.requests();
        if repick.picking {
            if let Err(error) = requests.pick_cancel(&repick.tab).await {
                // It still runs: the person can cancel it again, and what they
                // pick has a place to go.
                self.notes.repick = Some(repick);
                return Err(error);
            }
            // Until its end is heard, no other pick can start and take it.
            (self.notes.picker).insert(repick.tab.0.clone(), PickerState::Cancelling);
        }
        if let Some(pick) = repick.picked {
            match requests.notes().discard_note_pick(&repick.note).await {
                // Its note is gone, and the pick with it.
                Err(clast_browser_sdk::Error::Service(_)) => {}
                done => done?,
            }
            self.notes.picked.remove(&(repick.note, pick.pick));
        }
        Ok(())
    }

    /// Refuses to send a reply to `note` with another pick than its writer
    /// saw, or before the one they are making.
    fn check_repick(&self, note: &str, pick: Option<u64>) -> Result<()> {
        let Some(repick) = self.notes.repick(note) else {
            return Ok(());
        };
        let picked = repick.picked.as_ref().map(|picked| picked.pick);
        if !repick.picking && picked == pick {
            return Ok(());
        }
        Err(clast_browser_sdk::Error::Service(
            clast_browser_sdk::ErrorBody {
                code: ErrorCode::Busy,
                message: "The pick for this reply changed. Check it, then send again.".into(),
            },
        ))
    }

    #[cfg(target_os = "macos")]
    pub(super) async fn pause_annotation(&mut self, tab: &Tab) -> Result<()> {
        if let Some(annotation) = self.notes.annotations.get_mut(&tab.0)
            && annotation.armed()
        {
            self.tabs.requests().pick_cancel(tab).await?;
            annotation.picker = MovePicker::Pausing;
        }
        Ok(())
    }

    pub(super) async fn rearm_annotation(&mut self, tab: &Tab) -> Result<()> {
        if let Some(annotation) = self.notes.annotations.get_mut(&tab.0)
            && annotation.picker == MovePicker::Idle
        {
            self.tabs.requests().pick_start(tab).await?;
            annotation.picker = MovePicker::Armed;
        }
        Ok(())
    }

    pub(super) async fn act_on_notes(&mut self, action: NotesAction) -> Result<()> {
        match action {
            NotesAction::Annotate(tab) => {
                if self.notes.picker(&tab).is_none() {
                    self.tabs.requests().pick_start(&tab).await?;
                    self.notes.arm_move(&tab);
                    self.notes.picker.insert(tab.0, PickerState::Picking);
                }
                return Ok(());
            }
            NotesAction::UndoMove(tab) => {
                let Some(previous) = self.notes.previous_selection(&tab) else {
                    return Ok(());
                };
                let mut revision = None;
                for target in previous {
                    let scope = clast_browser_sdk::SnapshotScope {
                        root: Some(clast_browser_sdk::Target::Ref(target.reference.clone())),
                        depth: Some(0),
                        ..Default::default()
                    };
                    revision = self
                        .tabs
                        .requests()
                        .snapshot_scoped(&tab, scope)
                        .await
                        .ok()
                        .map(|snap| snap.revision)
                        .filter(|revision| *revision == target.revision);
                    if revision.is_none() {
                        break;
                    }
                }
                self.notes.undo_move(&tab, revision);
                self.schedule_markers();
                return Ok(());
            }
            NotesAction::StartPick(tab) => {
                if self.notes.picker(&tab).is_none() {
                    self.tabs.requests().pick_start(&tab).await?;
                    self.notes.picker.insert(tab.0, PickerState::Picking);
                }
                return Ok(());
            }
            NotesAction::CancelPick(tab) => {
                if self.notes.picker(&tab) == Some(&PickerState::Picking) {
                    self.tabs.requests().pick_cancel(&tab).await?;
                    self.notes.picker.insert(tab.0, PickerState::Cancelling);
                }
                return Ok(());
            }
            NotesAction::PickAgain { note, tab } => {
                if self.notes.picker(&tab).is_some() {
                    return Ok(());
                }
                if self.notes.repick(&note).is_none() {
                    self.drop_repick().await?;
                }
                self.tabs.requests().pick_start(&tab).await?;
                self.notes
                    .picker
                    .insert(tab.0.clone(), PickerState::Picking);
                // Until the next one is there, the last pick stays.
                let earlier = self.notes.repick.take().and_then(|repick| repick.picked);
                self.notes.repick = Some(Repick {
                    note,
                    tab,
                    picking: true,
                    picked: earlier,
                    error: None,
                    missed: false,
                });
                return Ok(());
            }
            NotesAction::DropPick => return self.drop_repick().await,
            // Escape ends only the pick, and the reply keeps what it has.
            NotesAction::Discard(tab) if self.notes.repicks(&tab.0) => {
                self.tabs.requests().pick_cancel(&tab).await?;
                self.notes.picker.insert(tab.0, PickerState::Cancelling);
                return Ok(());
            }
            NotesAction::Discard(tab) => {
                if self
                    .notes
                    .annotations
                    .get(&tab.0)
                    .is_some_and(Annotation::armed)
                {
                    self.tabs.requests().pick_cancel(&tab).await?;
                }
                self.notes.annotations.remove(&tab.0);
                if self.notes.picker(&tab).is_some() {
                    self.notes.picker.remove(&tab.0);
                    self.schedule_markers();
                }
                return Ok(());
            }
            NotesAction::Open(id) => {
                self.open_note(id);
                return Ok(());
            }
            NotesAction::GoToPage(id) => {
                let Some(note) = self.notes.notes.iter().find(|note| note.note == id) else {
                    return Ok(());
                };
                let (tab, url) = (Tab(note.tab.clone()), note.url.clone());
                // On the shown tab, the load's start takes down the notice
                // that its page reloaded.
                let shown = self.tabs().active().is_some_and(|open| open.tab == tab);
                if shown || self.tabs.select_now(&tab) {
                    self.tabs.load(tab, Load::Address(url)).await?;
                    // The marker and outline return once the page loads.
                    self.open_note(Some(id));
                }
                return Ok(());
            }
            NotesAction::Queue { tab, text } => {
                let Some(PickerState::Picked {
                    reference,
                    revision,
                }) = self.notes.picker.get(&tab.0)
                else {
                    return Ok(());
                };
                let requests = self.tabs.requests();
                if let Some(annotation) = self.notes.annotations.get_mut(&tab.0) {
                    if let Err(error) = annotation.queue(requests, &tab, &text).await {
                        self.notes
                            .picker
                            .insert(tab.0.clone(), annotation.picker_state());
                        self.refresh_notes().await;
                        return Err(error);
                    }
                } else {
                    create_draft(requests, &tab, None, reference, *revision, &text).await?;
                }
                self.notes.picker.remove(&tab.0);
                if self
                    .notes
                    .annotations
                    .remove(&tab.0)
                    .is_some_and(|a| a.armed())
                {
                    self.tabs.requests().pick_cancel(&tab).await?;
                }
            }
            NotesAction::Send(tab) => {
                self.tabs.requests().notes().send_tab_notes(&tab).await?;
            }
            NotesAction::Edit {
                note,
                request_revision,
                text,
            } => {
                let result = self
                    .tabs
                    .requests()
                    .notes()
                    .edit_note(&note, request_revision, &text)
                    .await;
                return self.finish_note_edit(result).await;
            }
            NotesAction::EditGroup { members, text } => {
                let mut refused = Vec::new();
                for (id, revision) in members {
                    let result = self
                        .tabs
                        .requests()
                        .notes()
                        .edit_note(&id, revision, &text)
                        .await;
                    match result {
                        Ok(saved) => self.notes.keep_edit(saved),
                        Err(Error::Service(error)) => refused.push((id, error)),
                        Err(error) => return Err(error),
                    }
                }
                self.refresh_notes().await;
                if let Some((_, error)) = refused.first() {
                    let notes = refused
                        .iter()
                        .map(|(id, error)| format!("{id}: {}", error.message))
                        .collect::<Vec<_>>()
                        .join("\n");
                    return Err(Error::Service(clast_browser_sdk::ErrorBody {
                        code: error.code,
                        message: format!("Could not save these notes:\n{notes}"),
                    }));
                }
                return Ok(());
            }
            NotesAction::Reply {
                note,
                request_revision,
                text,
                pick,
            } => {
                self.check_repick(&note, pick)?;
                let result = self
                    .tabs
                    .requests()
                    .notes()
                    .reply_note_on(&note, request_revision, &text, pick)
                    .await;
                return self.finish_note_edit(result).await;
            }
            NotesAction::FollowUp { note, text, pick } => {
                self.check_repick(&note, pick)?;
                let result = self
                    .tabs
                    .requests()
                    .notes()
                    .follow_up_note_on(&note, &text, pick)
                    .await;
                return self.finish_note_edit(result).await;
            }
            NotesAction::LoadRoundCapture { note, round } => {
                self.load_round_capture(note, round);
                return Ok(());
            }
            NotesAction::LoadHistoryPicks(note) => {
                self.notes.history_requested.insert(note);
                self.fetch_captures();
                return Ok(());
            }
            NotesAction::Resolve(id) => {
                self.tabs.requests().notes().resolve_note(&id).await?;
            }
            NotesAction::Reopen(id) => {
                self.tabs.requests().notes().reopen_note(&id).await?;
            }
            NotesAction::Link { notes, open } => {
                let result = self.tabs.requests().notes().link_notes(&notes).await;
                return self.finish_group_change(result, open).await;
            }
            NotesAction::Unlink(id) => {
                let result = self.tabs.requests().notes().unlink_note(&id).await;
                return self.finish_group_change(result, id).await;
            }
            NotesAction::SendAgain(id) => {
                self.tabs.requests().notes().send_note_again(&id).await?;
            }
        }
        self.refresh_notes().await;
        Ok(())
    }

    async fn finish_group_change(&mut self, result: Result<Vec<Note>>, open: String) -> Result<()> {
        match result {
            Ok(members) => {
                for member in members {
                    if let Some(note) = self
                        .notes
                        .notes
                        .iter_mut()
                        .find(|note| note.note == member.note)
                    {
                        note.group = member.group;
                    }
                }
                self.open_note(Some(open));
                self.refresh_notes().await;
                Ok(())
            }
            Err(error @ Error::Service(_)) => {
                self.refresh_notes().await;
                Err(group_refusal(error))
            }
            Err(error) => Err(error),
        }
    }

    async fn finish_note_edit(&mut self, result: Result<Note>) -> Result<()> {
        match result {
            Ok(saved) => {
                // The service gave the pick to the request, or forgot it.
                self.notes.repick.take_if(|repick| !repick.picking);
                self.notes.keep_edit(saved);
                self.refresh_notes().await;
                Ok(())
            }
            Err(error @ clast_browser_sdk::Error::Service(_)) => {
                // The latest state explains a pickup or revision conflict.
                self.refresh_notes().await;
                Err(error)
            }
            Err(error) => Err(error),
        }
    }

    fn open_note(&mut self, id: Option<String>) {
        self.markers.reveal.clone_from(&id);
        self.notes.open(id);
        self.schedule_markers();
        self.fetch_captures();
    }

    /// Re-read the note list. Images and markers follow in the
    /// background, so the request connection is free again right away.
    pub(super) async fn refresh_notes(&mut self) {
        match self.read_notes().await {
            Ok(()) => self.notes.unavailable = None,
            Err(error) => self.notes.unavailable = Some(error.to_string()),
        }
        self.fetch_captures();
        self.schedule_markers();
    }

    async fn read_notes(&mut self) -> Result<()> {
        let notes = &mut self.notes;
        // The SDK flag includes the person's drafts in the workspace list.
        notes.notes = self.tabs.requests().notes().list_notes(true).await?;
        notes.captures.retain(|id, capture| {
            notes
                .notes
                .iter()
                .any(|note| note.note == *id && note.answer.as_ref() == Some(&capture.answer))
        });
        let listed = |id: &String| notes.notes.iter().any(|note| &note.note == id);
        notes.pinned.retain(|id, _| listed(id));
        notes.round_captures.retain(|id, _| listed(id));
        notes.history_requested.retain(listed);
        if !(notes.repick.as_ref()).is_none_or(|repick| listed(&repick.note)) {
            notes.repick = None;
        }
        let picks: HashSet<_> = (notes.picks())
            .map(|(id, pick)| (id.clone(), pick))
            .collect();
        notes.picked.retain(|key, _| picks.contains(key));
        if !notes.opened.as_ref().is_some_and(listed) {
            notes.opened = None;
        }
        notes.group_selection.retain(|_, id| listed(id));
        Ok(())
    }

    fn load_round_capture(&mut self, note: String, round: u64) {
        let notes = &mut self.notes;
        if matches!(
            notes.round_capture(&note, round),
            Some(RoundCapture::Loading | RoundCapture::Ready(_))
        ) || !notes.notes.iter().any(|item| {
            item.note == note
                && item
                    .history
                    .iter()
                    .any(|item| item.round == round && item.screenshot)
        }) {
            return;
        }
        notes
            .round_captures
            .entry(note.clone())
            .or_default()
            .insert(round, RoundCapture::Loading);
        self.captures.requested_rounds.push((note, round));
        self.fetch_captures();
    }

    fn fetch_captures(&mut self) {
        if !self.captures.jobs.is_empty() {
            self.captures.stale = true;
            return;
        }
        self.captures.stale = false;
        let notes = &self.notes;
        let (wanted, visible) = notes.current_captures();
        let picks: HashSet<_> = notes.wanted_picks().collect();
        let rounds = std::mem::take(&mut self.captures.requested_rounds);
        let current = !picks.is_empty() || !wanted.is_empty();
        if !current && rounds.is_empty() {
            return;
        }
        self.captures.fetching_rounds.clone_from(&rounds);
        self.notes.loading_images = current;
        let (socket, token) = self.tabs.access();
        let visible_tx = self.captures.visible_tx.clone();
        self.captures.jobs.spawn(async move {
            let mut update = CaptureUpdate::default();
            let mut client = match Client::connect(socket, &token).await {
                Ok(client) => client,
                Err(error) => {
                    update.error = Some(error);
                    return update;
                }
            };
            for (index, request) in wanted.into_iter().enumerate() {
                if index > 0 && index == visible {
                    // Show these pairs while the remaining members load.
                    let _ = visible_tx.send(std::mem::take(&mut update));
                }
                let (id, image) = match &request {
                    CurrentCapture::Pinned(id) => (id, NoteImage::Pinned),
                    CurrentCapture::Answer(id, ..) => (id, NoteImage::Answer),
                };
                match client.notes().note_image(id, image).await {
                    Ok(shot) => match request {
                        CurrentCapture::Pinned(id) => update.pinned.push((id, shot.into())),
                        CurrentCapture::Answer(id, answer, epoch) => update.captures.push((
                            id,
                            epoch,
                            Capture {
                                answer,
                                image: shot.into(),
                            },
                        )),
                    },
                    // One unavailable image does not hide the rest of the batch.
                    Err(clast_browser_sdk::Error::Service(_)) => {}
                    Err(error) => {
                        update.error = Some(error);
                        return update;
                    }
                }
            }
            for (id, pick) in picks {
                match client.notes().note_pick_image(&id, pick).await {
                    Ok(shot) => update.picked.push(((id, pick), shot.into())),
                    Err(clast_browser_sdk::Error::Service(_)) => {}
                    Err(error) => {
                        update.error = Some(error);
                        return update;
                    }
                }
            }
            for (note, round) in rounds {
                match client.notes().note_round_image(&note, round).await {
                    Ok(shot) => update.rounds.push((note, round, shot.into())),
                    Err(clast_browser_sdk::Error::Service(_)) => {}
                    Err(_) => break,
                }
            }
            update
        });
    }

    /// Only keep images for current notes and answers.
    pub(super) fn finish_captures(&mut self, update: Option<CaptureUpdate>) {
        if let Ok(visible) = self.captures.visible.try_recv() {
            self.notes.keep_captures(visible);
        }
        let notes = &mut self.notes;
        let current = std::mem::take(&mut notes.loading_images);
        match update {
            Some(mut update) => {
                if current {
                    notes.images_unavailable = update
                        .error
                        .take()
                        .map(|error| format!("Note images are unavailable: {error}"));
                }
                notes.keep_captures(update);
            }
            None if current => {
                notes.images_unavailable = Some("Note images are unavailable.".into());
            }
            None => {}
        }
        for (id, round) in self.captures.fetching_rounds.drain(..) {
            if let Some(capture) = notes
                .round_captures
                .get_mut(&id)
                .and_then(|r| r.get_mut(&round))
                && matches!(capture, RoundCapture::Loading)
            {
                *capture = RoundCapture::Unavailable;
            }
        }
        if self.captures.stale {
            self.fetch_captures();
        }
    }

    /// Record a change markers depend on and sync if nothing holds it back.
    pub(super) fn schedule_markers(&mut self) {
        self.markers.changed();
        self.start_markers();
    }

    /// Takes the outline of an unfinished note off the page when the window
    /// leaves the tab. The badges can be another window's too, and stay, but
    /// under a dialog only an empty set gets through.
    pub(super) async fn clear_outline(&mut self, tab: &Tab) {
        self.markers.jobs.shutdown().await;
        if !self.markers.outlined.contains(&tab.0) {
            return;
        }
        let ids = self.notes.marker_ids(tab);
        let requests = self.tabs.requests();
        if let Err(error) = requests.notes().set_note_markers(tab, &ids).await
            && error.code() == Some(ErrorCode::DialogOpen)
        {
            let _ = requests.notes().set_note_markers(tab, &[]).await;
        }
    }

    pub(super) fn start_markers(&mut self) {
        if !self.markers.ready() {
            return;
        }
        // A loading or sleeping tab keeps the change; its finished load or
        // wake starts the sync.
        let Some(tab) = self
            .tabs()
            .active()
            .filter(|tab| !tab.loading && !self.markers.asleep.contains(&tab.tab.0))
            .map(|tab| tab.tab.clone())
        else {
            return;
        };
        self.markers.dirty = false;
        let ids = self.notes.marker_ids(&tab);
        let outline = self.notes.outline(&tab, self.markers.reveal.as_deref());
        if ids.is_empty()
            && outline.is_none()
            && !self.markers.outlined.contains(&tab.0)
            && !self.notes.missing.contains_key(&tab.0)
            && !self.notes.together.contains_key(&tab.0)
        {
            return;
        }
        let outlined = outline.is_some();
        self.markers.outline_sent(&tab.0, outlined);
        // Scroll only once: a successful sync that asked for it ends it.
        let revealed = match &outline {
            Some(MarkerOutline::Note { note, reveal: true }) => Some(note.clone()),
            _ => None,
        };
        let (socket, token) = self.tabs.access();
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
                            revealed,
                            outlined,
                            client: None,
                            reply: Err(error),
                        };
                    }
                },
            };
            let reply = client
                .notes()
                .set_note_markers_outlined(&tab, &ids, outline)
                .await;
            // A service error leaves the connection usable.
            let client = match &reply {
                Ok(_) | Err(clast_browser_sdk::Error::Service(_)) => Some(client),
                Err(_) => None,
            };
            MarkerUpdate {
                tab,
                ids,
                revealed,
                outlined,
                client,
                reply,
            }
        });
    }

    pub(super) fn finish_markers(&mut self, update: Option<MarkerUpdate>) -> bool {
        let Some(MarkerUpdate {
            tab,
            ids,
            revealed,
            outlined,
            client,
            reply,
        }) = update
        else {
            // The task panicked: treat it as a failed sync.
            self.markers.failed(Instant::now());
            return false;
        };
        self.markers.client = client;
        self.markers
            .outline_applied(&tab.0, outlined, reply.is_ok());
        if reply.is_ok() && revealed.is_some() && self.markers.reveal == revealed {
            self.markers.reveal = None;
        }
        let notes = &mut self.notes;
        if self.tabs.tabs().get(&tab).is_none() {
            // The closed tab's sync says nothing about the next one.
            self.markers.outlined.remove(&tab.0);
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
                let together = if result.together.is_empty() {
                    notes.together.remove(&tab.0).is_some()
                } else if notes.together.get(&tab.0) != Some(&result.together) {
                    notes.together.insert(tab.0.clone(), result.together);
                    true
                } else {
                    false
                };
                if ids.is_empty() {
                    return notes.missing.remove(&tab.0).is_some() || together;
                }
                let missing: HashSet<_> = result.missing.into_iter().collect();
                // The sync to come says it, if it is still so.
                if self.markers.dirty && !missing.is_empty() {
                    // Others may be drawn, for a later sync to clear.
                    notes.missing.entry(tab.0).or_default();
                    return together;
                }
                if notes.missing.get(&tab.0) != Some(&missing) {
                    notes.missing.insert(tab.0.clone(), missing);
                    return true;
                }
                return together;
            }
            Err(error) if error.code() == Some(ErrorCode::Unsupported) => {
                self.markers.unsupported = true;
            }
            Err(_) => self.markers.failed(Instant::now()),
        }
        false
    }
}

fn group_refusal(error: Error) -> Error {
    match error {
        Error::Service(mut body)
            if body.code == ErrorCode::Unsupported
                || (body.code == ErrorCode::BadRequest
                    && body.message == "unknown or malformed operation") =>
        {
            body.message = "This service cannot link or unlink notes yet.".into();
            Error::Service(body)
        }
        error => error,
    }
}

#[cfg(test)]
mod tests {
    use clast_browser_sdk::Bounds;

    use super::*;

    #[test]
    fn a_service_without_note_linking_has_a_plain_refusal() {
        for (code, message, expected) in [
            (
                ErrorCode::BadRequest,
                "unknown or malformed operation",
                "This service cannot link or unlink notes yet.",
            ),
            (
                ErrorCode::Unsupported,
                "unsupported operation",
                "This service cannot link or unlink notes yet.",
            ),
            (
                ErrorCode::Forbidden,
                "only the person changes note groups in this workspace",
                "only the person changes note groups in this workspace",
            ),
            (
                ErrorCode::WrongPage,
                "note n2 is on another tab or page",
                "note n2 is on another tab or page",
            ),
        ] {
            let error = Error::Service(clast_browser_sdk::ErrorBody {
                code,
                message: message.into(),
            });
            let Error::Service(body) = group_refusal(error) else {
                panic!("expected a service refusal");
            };
            assert_eq!(body.message, expected);
        }
    }

    #[test]
    fn unresolved_notes_protect_only_their_own_tab() {
        let tab = Tab("a".into());
        let mut note = Note {
            note: "n1".into(),
            tab: tab.0.clone(),
            url: "https://example.test".into(),
            revision: 1,
            r#ref: "e1".into(),
            element: clast_browser_sdk::Untrusted {
                origin: "https://example.test".into(),
                nonce: "fixture".into(),
                text: "button".into(),
            },
            text: "Check this".into(),
            request_revision: Some(1),
            round: Some(1),
            history: Vec::new(),
            linked_to: None,
            group: None,
            pick: None,
            legacy_locked: false,
            unreached: false,
            status: NoteStatus::Draft,
            screenshot: false,
            answer: None,
        };
        for status in [
            NoteStatus::Draft,
            NoteStatus::Open,
            NoteStatus::Acknowledged,
            NoteStatus::Answered,
        ] {
            note.status = status;
            assert!(has_open_note(std::slice::from_ref(&note), &tab));
            assert!(!has_open_note(
                std::slice::from_ref(&note),
                &Tab("b".into())
            ));
        }
        note.status = NoteStatus::Resolved;
        assert!(!has_open_note(&[note], &tab));
    }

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
    fn a_failed_outline_clear_is_retried() {
        let mut sync = MarkerSync::new();
        sync.outline_sent("t1", true);
        sync.outline_applied("t1", true, true);
        assert!(sync.outlined.contains("t1"), "the outline is drawn");
        // The pick is discarded: the clearing sync fails.
        sync.outline_sent("t1", false);
        sync.outline_applied("t1", false, false);
        assert!(
            sync.outlined.contains("t1"),
            "a note-free tab still syncs to clear it"
        );
        sync.outline_sent("t1", false);
        sync.outline_applied("t1", false, true);
        assert!(!sync.outlined.contains("t1"));
    }

    #[test]
    fn the_picked_element_is_outlined_before_the_open_note() {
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
            request_revision: Some(1),
            round: Some(1),
            history: Vec::new(),
            linked_to: None,
            group: None,
            pick: None,
            legacy_locked: false,
            unreached: false,
            status: NoteStatus::Resolved,
            screenshot: true,
            answer: None,
        };
        let mut frame = NotesFrame {
            notes: vec![note],
            ..NotesFrame::default()
        };
        let (t1, t2) = (Tab("t1".into()), Tab("t2".into()));
        assert_eq!(frame.outline(&t1, Some("n1")), None, "nothing is open");
        assert!(
            frame.marker_ids(&t1).is_empty(),
            "a resolved note has no marker"
        );
        frame.opened = Some("n1".into());
        assert_eq!(
            frame.outline(&t1, Some("n1")),
            Some(MarkerOutline::Note {
                note: "n1".into(),
                reveal: true
            }),
            "a resolved note can still be opened"
        );
        assert_eq!(
            frame.marker_ids(&t1),
            ["n1"],
            "the open note is tracked, so its missing state is kept"
        );
        assert_eq!(
            frame.outline(&t1, Some("n2")),
            Some(MarkerOutline::Note {
                note: "n1".into(),
                reveal: false
            }),
            "only the note that asked for it scrolls"
        );
        assert_eq!(
            frame.outline(&t2, Some("n1")),
            None,
            "it belongs to another tab"
        );
        frame.picker.insert(
            "t1".into(),
            PickerState::Picked {
                reference: "e4".into(),
                revision: 3,
            },
        );
        assert_eq!(
            frame.outline(&t1, Some("n1")),
            Some(MarkerOutline::Picked {
                r#ref: "e4".into(),
                revision: 3,
                others: Vec::new(),
            })
        );
        frame.picker.insert("t1".into(), PickerState::Picking);
        assert!(matches!(
            frame.outline(&t1, None),
            Some(MarkerOutline::Note { .. })
        ));
    }

    #[test]
    fn comparison_requires_matching_capture_metadata() {
        use clast_browser_sdk::{CaptureGeometry, NoteCaptureTarget};

        let geometry = CaptureGeometry {
            viewport: [800., 600.],
            crop: [10., 20., 100., 50.],
            scale: 1.,
        };
        let metadata = NoteCapture {
            target: NoteCaptureTarget::Element("t1:3:e1".into()),
            geometry: Some(geometry),
        };
        let image = CaptureImage {
            png: Arc::new(vec![1]),
            metadata: Some(metadata.clone()),
        };
        let mut frame = NotesFrame::default();
        frame.pinned.insert("n1".into(), image.clone());
        let mut answer = Capture {
            answer: NoteAnswer {
                text: "Confirmed".into(),
                url: "https://example.com/".into(),
                revision: 4,
                element_missing: false,
                screenshot: true,
                round: Some(2),
            },
            image,
        };
        frame
            .round_captures
            .entry("n1".into())
            .or_default()
            .insert(1, RoundCapture::Ready(answer.image.clone()));
        let mut check = |answer: &Capture, expected| {
            frame.captures.insert("n1".into(), answer.clone());
            assert_eq!(frame.comparison("n1", None), expected);
            assert_eq!(frame.comparison("n1", Some(1)), Ok(()));
            assert_eq!(
                frame.comparison("n1", Some(3)),
                Err("Round image unavailable")
            );
        };

        check(&answer, Ok(()));
        answer.image.metadata = None;
        check(&answer, Err("Missing capture geometry"));
        answer.image.metadata = Some(NoteCapture {
            geometry: None,
            ..metadata.clone()
        });
        check(&answer, Err("Missing capture geometry"));
        answer.answer.element_missing = true;
        check(&answer, Err("Viewport fallback"));
        answer.answer.element_missing = false;
        answer.image.metadata = Some(NoteCapture {
            target: NoteCaptureTarget::Viewport,
            ..metadata.clone()
        });
        check(&answer, Err("Viewport fallback"));
        answer.image.metadata = Some(NoteCapture {
            target: NoteCaptureTarget::Element("t1:3:e2".into()),
            ..metadata.clone()
        });
        check(&answer, Err("Different targets"));
        for (different, reason) in [
            (
                CaptureGeometry {
                    scale: 2.,
                    ..geometry
                },
                "Different scales",
            ),
            (
                CaptureGeometry {
                    viewport: [900., 600.],
                    ..geometry
                },
                "Different viewports",
            ),
            (
                CaptureGeometry {
                    crop: [20., 20., 100., 50.],
                    ..geometry
                },
                "Different crops",
            ),
        ] {
            answer.image.metadata = Some(NoteCapture {
                geometry: Some(different),
                ..metadata.clone()
            });
            check(&answer, Err(reason));
        }
    }

    #[test]
    fn a_late_pick_does_not_go_to_the_next_reply() {
        let tab = Tab("t1".into());
        let mut frame = NotesFrame {
            repick: Some(Repick {
                note: "n1".into(),
                tab: tab.clone(),
                picking: true,
                picked: None,
                error: None,
                missed: false,
            }),
            ..Default::default()
        };
        frame.picker.insert("t1".into(), PickerState::Picking);
        let picked = Event::Picked {
            tab: "t1".into(),
            r#ref: "e1".into(),
            bounds: Bounds {
                x: 0.,
                y: 0.,
                width: 1.,
                height: 1.,
            },
            revision: 1,
            extend: false,
            in_row: false,
        };
        let ended = Event::PickCancelled { tab: "t1".into() };
        // It can be of the page before this one, whose pick goes on.
        frame.apply_picker_event(&Event::NavigationCommitted {
            tab: "t1".into(),
            url: "http://a/".into(),
        });
        assert!(frame.picking(&tab));
        assert!(frame.repick_missed(&ended), "nobody asked for that end");
        // Asked to end, it holds the tab's picker until its end is heard.
        for end in [&picked, &ended] {
            frame.picker.insert("t1".into(), PickerState::Cancelling);
            assert!(!frame.picking(&tab));
            assert!(!frame.repick_missed(end));
            frame.apply_picker_event(end);
            assert_eq!(frame.picker(&tab), None);
        }
        frame.settle_repick();
        assert!(!frame.repick("n1").unwrap().picking);
    }

    #[test]
    fn an_answer_is_compared_with_what_its_own_round_was_about() {
        let element = clast_browser_sdk::Untrusted {
            origin: "http://a".into(),
            nonce: "n".into(),
            text: String::new(),
        };
        let pick = |pick| {
            Some(NotePick {
                pick,
                url: "http://a/".into(),
                revision: 1,
                r#ref: "e2".into(),
                element: element.clone(),
            })
        };
        let round = |round, pick| clast_browser_sdk::NoteRound {
            round,
            request_revision: round,
            text: String::new(),
            pick,
            status: NoteStatus::Answered,
            answer: None,
            screenshot: true,
        };
        let mut note: Note = serde_json::from_value(serde_json::json!({
            "note": "n1", "tab": "t1", "round": 4, "url": "http://a/", "revision": 1,
            "ref": "e1", "element": element, "text": "", "status": "open",
        }))
        .unwrap();
        note.history = vec![round(1, None), round(2, pick(7)), round(3, pick(7))];
        let mut frame = NotesFrame {
            notes: vec![note],
            ..Default::default()
        };
        let about = |frame: &NotesFrame, round| frame.answered_pick("n1", round);
        assert_eq!(about(&frame, Some(1)), None);
        assert_eq!(about(&frame, Some(2)), Some(7));
        assert_eq!(about(&frame, None), None, "the next text has no pick");
        frame.notes[0].pick = pick(9);
        assert_eq!(about(&frame, None), Some(9));
        // Reopened, the note shows the answer of the round before.
        frame.notes[0].answer = Some(NoteAnswer {
            round: Some(3),
            screenshot: true,
            text: String::new(),
            url: "http://a/".into(),
            revision: 1,
            element_missing: false,
        });
        assert_eq!(about(&frame, None), Some(7));
        let wanted: HashSet<_> = frame.picks().map(|(_, pick)| pick).collect();
        assert_eq!(wanted, HashSet::from([7, 9]));
        assert_eq!(frame.wanted_picks().collect::<Vec<_>>(), [("n1".into(), 9)]);
        frame.history_requested.insert("n1".into());
        let wanted: HashSet<_> = frame.wanted_picks().map(|(_, pick)| pick).collect();
        assert_eq!(wanted, HashSet::from([7, 9]));
    }

    #[test]
    fn the_shown_members_before_and_after_are_requested_first() {
        let mut frame = NotesFrame::default();
        for id in ["n1", "n2", "n3", "n4"] {
            frame.notes.push(serde_json::from_value(serde_json::json!({
                "note": id, "tab": "t1", "round": 1, "url": "https://example.test/",
                "revision": 1, "ref": "e1", "group": (id != "n4").then_some("n1"),
                "screenshot": true,
                "element": {"origin": "https://example.test", "nonce": "fixture", "text": "button"},
                "text": "Check the size", "status": "answered",
                "answer": {
                    "round": 1, "screenshot": true, "text": "Done",
                    "url": "https://example.test/", "revision": 2
                }
            })).unwrap());
        }
        let order = |frame: &NotesFrame| {
            frame
                .current_captures()
                .0
                .into_iter()
                .map(|request| match request {
                    CurrentCapture::Pinned(id) => (id, NoteImage::Pinned),
                    CurrentCapture::Answer(id, ..) => (id, NoteImage::Answer),
                })
                .collect::<Vec<_>>()
        };
        let pairs = |ids: [&str; 4]| {
            ids.into_iter()
                .flat_map(|id| {
                    [
                        (id.to_owned(), NoteImage::Pinned),
                        (id.to_owned(), NoteImage::Answer),
                    ]
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(order(&frame), pairs(["n1", "n4", "n2", "n3"]));
        assert_eq!(frame.current_captures().1, 4);
        frame.open(Some("n3".into()));
        assert_eq!(order(&frame), pairs(["n3", "n4", "n1", "n2"]));
        frame.open(None);
        assert_eq!(order(&frame), pairs(["n3", "n4", "n1", "n2"]));
    }

    #[test]
    fn an_image_fetched_before_an_invalidation_is_not_kept() {
        let answer = NoteAnswer {
            text: "Confirmed".into(),
            url: "https://example.com/".into(),
            revision: 3,
            element_missing: false,
            screenshot: true,
            round: Some(1),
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
            request_revision: Some(1),
            round: Some(1),
            history: Vec::new(),
            linked_to: None,
            group: None,
            pick: None,
            legacy_locked: false,
            unreached: false,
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
            image: CaptureImage {
                png: Arc::new(vec![byte]),
                metadata: None,
            },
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

        frame.invalidate_capture("n1");
        frame.notes[0].round = Some(2);
        assert!(
            frame.uncaptured().is_empty(),
            "a carried answer loads only on demand"
        );
        frame.notes[0].round = Some(1);
        frame.notes[0].answer.as_mut().unwrap().screenshot = false;
        assert!(
            frame.uncaptured().is_empty(),
            "a missing PNG is never requested"
        );
    }

    /// #955: the panel lists the active tab's notes apart from the others'.
    #[test]
    fn notes_split_by_the_active_tab() {
        let note = |id: &str, tab: &str, status| Note {
            note: id.into(),
            tab: tab.into(),
            url: "https://example.com/".into(),
            revision: 1,
            r#ref: "e1".into(),
            element: clast_browser_sdk::Untrusted {
                origin: "https://example.com".into(),
                nonce: "n".into(),
                text: "- button \"Confirm\"".into(),
            },
            text: "Check it".into(),
            request_revision: Some(1),
            round: Some(1),
            history: Vec::new(),
            linked_to: None,
            group: None,
            pick: None,
            legacy_locked: false,
            unreached: false,
            status,
            screenshot: false,
            answer: None,
        };
        let mut frame = NotesFrame {
            notes: vec![
                note("n1", "t1", NoteStatus::Draft),
                note("n2", "t2", NoteStatus::Draft),
                note("n3", "t2", NoteStatus::Open),
            ],
            ..NotesFrame::default()
        };
        let ids = |notes: Vec<&Note>| {
            notes
                .iter()
                .map(|n| n.note.clone())
                .collect::<Vec<String>>()
        };
        let (t1, t2) = (Tab("t1".into()), Tab("t2".into()));
        let (on, other) = frame.split(Some(&t2));
        assert_eq!(ids(on), ["n2", "n3"]);
        assert_eq!(ids(other), ["n1"]);
        assert_eq!(frame.drafts_on(&t2), 1, "Send counts only t2's drafts");
        assert_eq!(frame.drafts_on(&t1), 1);
        let (on, other) = frame.split(None);
        assert!(on.is_empty(), "no active tab: every note is another tab's");
        assert_eq!(other.len(), 3);

        frame.closed("t1");
        let (_, other) = frame.split(Some(&t2));
        assert_eq!(ids(other), ["n1"], "a closed tab's note stays listed");
        assert!(frame.missing(&frame.notes[0]), "and is marked missing");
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
    fn annotation_moves_only_while_armed_and_undo_restores_the_original_box() {
        let mut state = NotesFrame::default();
        let tab = Tab("a".into());
        let pick = |name: &str, x| Event::Picked {
            tab: "a".into(),
            r#ref: name.into(),
            revision: 7,
            extend: false,
            in_row: false,
            bounds: Bounds {
                x,
                y: 10.,
                width: 40.,
                height: 20.,
            },
        };
        state.picker.insert("a".into(), PickerState::Picking);
        state.arm_move(&tab);
        state.apply_picker_event(&pick("first", 10.));
        state.arm_move(&tab);
        let before = state.clone();
        state.apply_picker_event(&pick("first", 10.));
        state.arm_move(&tab);
        assert!(
            state != before,
            "a repeat pick must reach the focused editor"
        );
        assert!(state.previous_selection(&tab).is_none());
        state.apply_picker_event(&pick("second", 200.));
        assert!(
            matches!(state.picker(&tab), Some(PickerState::Picked { reference, .. }) if reference == "second")
        );
        state.undo_move(&tab, Some(7));
        assert_eq!(state.target(&tab).unwrap().bounds.x, 10.);
        assert!(
            matches!(state.picker(&tab), Some(PickerState::Picked { reference, .. }) if reference == "first")
        );
        state.arm_move(&tab);
        state.apply_picker_event(&pick("third", 300.));
        state.undo_move(&tab, Some(8));
        assert!(state.target(&tab).is_none());
        assert_eq!(state.picker(&tab), Some(&PickerState::Picking));
    }

    #[test]
    fn annotation_toggles_targets_and_plain_clicks_replace_only_the_last() {
        let mut frame = NotesFrame::default();
        let tab = Tab("a".into());
        frame.picker.insert(tab.0.clone(), PickerState::Picking);
        let pick = |frame: &mut NotesFrame, reference: &str, extend| {
            frame.arm_move(&tab);
            frame.apply_picker_event(&Event::Picked {
                tab: tab.0.clone(),
                r#ref: reference.into(),
                bounds: Bounds {
                    x: 10.,
                    y: 10.,
                    width: 40.,
                    height: 20.,
                },
                revision: 1,
                extend,
                in_row: false,
            });
        };
        let selected = |frame: &NotesFrame| {
            frame.annotations["a"]
                .selection()
                .iter()
                .map(|target| target.reference.clone())
                .collect::<Vec<_>>()
        };
        pick(&mut frame, "e1", false);
        pick(&mut frame, "e1", true);
        assert_eq!(
            selected(&frame),
            ["e1"],
            "a selection keeps its only target"
        );
        pick(&mut frame, "e2", true);
        pick(&mut frame, "e3", true);
        pick(&mut frame, "e1", false);
        assert_eq!(selected(&frame), ["e1", "e2", "e3"]);
        assert_eq!(frame.annotations["a"].moves(), 2);
        pick(&mut frame, "e2", true);
        assert_eq!(selected(&frame), ["e1", "e3"]);
        frame.undo_move(&tab, Some(1));
        assert_eq!(selected(&frame), ["e1", "e2", "e3"]);
        pick(&mut frame, "e4", false);
        assert_eq!(selected(&frame), ["e1", "e2", "e4"]);
        assert_eq!(frame.target(&tab).unwrap().reference, "e4");
        assert_eq!(
            frame.outline(&tab, None),
            Some(MarkerOutline::Picked {
                r#ref: "e4".into(),
                revision: 1,
                others: vec!["e1".into(), "e2".into()],
            })
        );
        frame.undo_move(&tab, None);
        assert!(
            selected(&frame).is_empty(),
            "a stale ref invalidates the selection"
        );
    }

    #[test]
    fn a_partly_added_selection_retries_only_the_unsaved_drafts_in_the_same_group() {
        let mut annotation = Annotation::default();
        let target = |reference: &str| TargetBox {
            reference: reference.into(),
            revision: 1,
            bounds: Bounds {
                x: 10.,
                y: 10.,
                width: 40.,
                height: 20.,
            },
            in_row: false,
            scrolls: 0,
        };
        for reference in ["e1", "e2", "e3"] {
            annotation.picked(target(reference), true);
        }
        let next = |annotation: &Annotation| {
            annotation
                .next_draft("Match heights")
                .map(|(target, first, text)| {
                    (
                        target.reference.clone(),
                        first.map(str::to_owned),
                        text.to_owned(),
                    )
                })
        };
        assert_eq!(
            next(&annotation),
            Some(("e1".into(), None, "Match heights".into()))
        );
        annotation.drafted("n1".into(), "Match heights");
        let error = annotation.add_refused(clast_browser_sdk::Error::Service(
            clast_browser_sdk::ErrorBody {
                code: ErrorCode::BadRequest,
                message: "Please retry.".into(),
            },
        ));
        assert!(
            error.to_string().contains("Added 1 of 3 elements."),
            "{error}"
        );
        assert_eq!(annotation.moves(), 0, "Undo cannot restore an added draft");
        let remaining = |annotation: &Annotation| {
            annotation
                .selection()
                .iter()
                .map(|target| target.reference.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(remaining(&annotation), ["e2", "e3"]);
        annotation.picked(target("e1"), true);
        assert_eq!(remaining(&annotation), ["e2", "e3"]);
        assert_eq!(
            next(&annotation),
            Some(("e2".into(), Some("n1".into()), "Match heights".into()))
        );
        annotation.drafted("n2".into(), "Match heights");
        assert_eq!(
            next(&annotation),
            Some(("e3".into(), Some("n1".into()), "Match heights".into()))
        );
        annotation.drafted("n3".into(), "Match heights");
        assert!(remaining(&annotation).is_empty());
        assert!(next(&annotation).is_none());
    }

    #[test]
    fn a_partly_added_selection_forms_a_new_group_if_its_first_draft_is_gone() {
        for code in [ErrorCode::NoteState, ErrorCode::UnknownNote] {
            let mut annotation = Annotation::default();
            for reference in ["e1", "e2", "e3"] {
                annotation.picked(
                    TargetBox {
                        reference: reference.into(),
                        revision: 1,
                        bounds: Bounds {
                            x: 10.,
                            y: 10.,
                            width: 40.,
                            height: 20.,
                        },
                        in_row: false,
                        scrolls: 0,
                    },
                    true,
                );
            }
            annotation.drafted("n1".into(), "Match heights");
            let next = |annotation: &Annotation| {
                let (target, first, words) = annotation.next_draft("Changed words").unwrap();
                (
                    target.reference.clone(),
                    first.map(str::to_owned),
                    words.to_owned(),
                )
            };
            assert!(!annotation.restarts_group(Some(ErrorCode::StaleRef)));
            assert_eq!(
                next(&annotation),
                ("e2".into(), Some("n1".into()), "Match heights".into())
            );
            assert!(annotation.restarts_group(Some(code)));
            assert!(
                !annotation.restarts_group(Some(code)),
                "retry without a group once"
            );
            assert_eq!(
                next(&annotation),
                ("e2".into(), None, "Match heights".into())
            );
            assert!(annotation.partly_added(), "the saved text stays locked");
            annotation.drafted("n2".into(), "Changed words");
            assert_eq!(
                next(&annotation),
                ("e3".into(), Some("n2".into()), "Match heights".into())
            );
        }
    }

    /// #352: a watched page does not say where a scroll moved its elements.
    #[test]
    fn a_target_is_placed_only_while_the_page_stays_as_it_was_at_its_click() {
        let mut state = NotesFrame::default();
        let tab = Tab("a".into());
        let pick = |name: &str| Event::Picked {
            tab: "a".into(),
            r#ref: name.into(),
            revision: 7,
            extend: false,
            in_row: false,
            bounds: Bounds {
                x: 10.,
                y: 10.,
                width: 40.,
                height: 20.,
            },
        };
        state.picker.insert("a".into(), PickerState::Picking);
        state.arm_move(&tab);
        assert!(!state.scrolled(&tab), "nothing is picked yet");
        state.clicked(&tab);
        // Scrolled before the pick's answer came: its box is from before.
        state.scrolled(&tab);
        state.apply_picker_event(&pick("first"));
        assert!(state.target_moved(&tab));

        state.arm_move(&tab);
        state.clicked(&tab);
        state.apply_picker_event(&pick("second"));
        assert!(!state.target_moved(&tab));
        assert!(state.scrolled(&tab), "the first scroll moves it");
        assert!(!state.scrolled(&tab), "the next ones tell nothing new");
        assert!(state.target_moved(&tab));

        // The same element picked again is no move, and has a place again.
        state.arm_move(&tab);
        state.clicked(&tab);
        state.apply_picker_event(&pick("second"));
        assert!(!state.target_moved(&tab));
        state.undo_move(&tab, Some(7));
        assert!(state.target_moved(&tab), "the first one is still elsewhere");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn recording_keeps_the_draft_until_both_stop_and_pick_end() {
        let tab = Tab("a".into());
        let pick = |name: &str| Event::Picked {
            tab: tab.0.clone(),
            r#ref: name.into(),
            revision: 7,
            extend: false,
            in_row: false,
            bounds: Bounds {
                x: 10.,
                y: 10.,
                width: 40.,
                height: 20.,
            },
        };
        for end in [
            Event::PickCancelled { tab: tab.0.clone() },
            pick("racing click"),
        ] {
            for stop_first in [true, false] {
                let mut state = NotesFrame::default();
                state.picker.insert(tab.0.clone(), PickerState::Picking);
                state.arm_move(&tab);
                state.apply_picker_event(&pick("original"));
                let original = state.clone();
                state.annotations.get_mut("a").unwrap().picker = MovePicker::Pausing;
                if stop_first {
                    state.annotations.get_mut("a").unwrap().recording_finished();
                    assert!(state.annotations["a"].picker == MovePicker::AwaitingPickEnd);
                    state.apply_picker_event(&end);
                } else {
                    state.apply_picker_event(&end);
                    assert!(state.annotations["a"].picker == MovePicker::Recording);
                    state.annotations.get_mut("a").unwrap().recording_finished();
                }
                assert!(state == original);
                state.arm_move(&tab);
                state.apply_picker_event(&pick("next"));
                assert_eq!(state.target(&tab).unwrap().reference, "next");
            }
        }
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
            extend: false,
            in_row: false,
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
            extend: false,
            in_row: false,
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
