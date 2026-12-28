//! Notes (#664): a person pins a note on an element, an agent acknowledges
//! it and answers with a capture of that element at a newer revision, and
//! the person resolves or reopens it. Notes are a workspace's, like its
//! tabs, and expire with its browser context.
//!
//! A ref only names an element in one revision. When a snapshot names the
//! element, the note keeps a path made from the element's line without the
//! ref (`- button "Save"`), its ancestors, and its position among elements
//! on that path. An answer finds the element by that path in the
//! current snapshot. If the path is gone or its number of elements changed,
//! the answer is flagged `element_missing`. Elements only the picker
//! names use their pinned ref in the original revision and, after it, the
//! DOM anchor the picker recorded (#821): the engine finds the element by
//! it, and the answer is flagged `element_missing` when nothing or several
//! elements match.

use std::collections::{HashMap, HashSet};

use clast_browser_protocol::{
    CaptureGeometry, ErrorBody, ErrorCode, Note, NoteAnswer, NoteCapture, NoteCaptureTarget,
    NoteImage, NotePick, NoteRound, NoteStatus, Reply, Untrusted,
};
use sha2::{Digest, Sha256};

/// Most notes a workspace keeps, and most bytes of PNG between them.
pub(crate) const MAX_NOTES: usize = 256;
const MAX_IMAGE_BYTES: usize = 64 << 20;
const MAX_ROUNDS: usize = 64;
/// Longest note or answer text, in bytes.
pub(crate) const MAX_TEXT: usize = 4 << 10;
/// Longest element line a note shows; the path itself is kept as a hash.
const MAX_LINE: usize = 1 << 10;

/// Where a note's element is: the hash of its path, its place among the
/// elements on that path and how many there were.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Element {
    /// The element's own line without its ref, cut to [`MAX_LINE`].
    pub(crate) line: String,
    path: [u8; 32],
    nth: usize,
    count: usize,
}

#[derive(Clone)]
pub(crate) struct Anchor {
    /// The semantic path, when the snapshot named this element.
    pub(crate) element: Option<Element>,
    /// The picker's DOM anchor, for an element the snapshot did not name.
    dom: Option<String>,
    /// The URL of the page the note was pinned on.
    url: String,
    pinned_revision: u64,
    pinned_ref: String,
    /// The engine forgot the pinned ref, as when the person hands the tab
    /// back.
    forgotten: bool,
}

impl Anchor {
    /// The pinned ref, if the element has no other name in `snapshot`'s
    /// document.
    fn picked_ref(&self, snapshot: &clast_browser_engine::PageSnapshot) -> Option<&str> {
        (self.element.is_none() && snapshot.revision == self.pinned_revision)
            .then_some(self.pinned_ref.as_str())
    }

    /// Asks the engine whether it still has the pinned ref, for
    /// [`Self::dom_at`].
    pub(crate) async fn check_ref(
        &mut self,
        ws: &impl clast_browser_engine::Context,
        tab: &clast_browser_engine::TabId,
        snapshot: &clast_browser_engine::PageSnapshot,
    ) {
        if let Some(r) = self.picked_ref(snapshot) {
            let kept = ws.has_picked_ref(tab, r, snapshot.revision).await;
            self.forgotten = !matches!(kept, Ok(true));
        }
    }

    pub(crate) fn url(&self) -> &str {
        &self.url
    }

    /// The snapshot shows the note's page (#950): its element is looked
    /// for only there, never in a lookalike on another page.
    pub(crate) fn on_page(&self, snapshot: &clast_browser_engine::PageSnapshot) -> bool {
        clast_browser_protocol::same_page(&self.url, &snapshot.url)
    }

    /// The DOM anchor to find the element by in `snapshot`'s page, when
    /// neither its semantic path nor its pinned ref can name it there. Only
    /// on the note's own origin: another site's lookalike is not it.
    pub(crate) fn dom_at(&self, snapshot: &clast_browser_engine::PageSnapshot) -> Option<&str> {
        let origin = crate::origin(&self.url);
        let looked_for = match snapshot.revision == self.pinned_revision {
            true => self.forgotten,
            false => origin != "unknown" && crate::origin(&snapshot.url) == origin,
        };
        (self.element.is_none() && looked_for).then_some(self.dom.as_deref()?)
    }

    fn pinned_at(&self, revision: u64) -> Option<String> {
        (revision == self.pinned_revision).then(|| self.pinned_ref.clone())
    }

    pub(crate) fn answer_ref(
        &self,
        snapshot: &clast_browser_engine::PageSnapshot,
    ) -> Option<String> {
        match &self.element {
            Some(element) => find(&snapshot.text, element),
            None => self.pinned_at(snapshot.revision),
        }
    }

    pub(crate) fn capture_target(
        &self,
        tab: &str,
        revision: u64,
        resolved: &str,
    ) -> NoteCaptureTarget {
        // Within a document, a label can move to another live node.
        if revision == self.pinned_revision {
            return capture_target(tab, revision, resolved);
        }
        // Across documents, an ordinal can find an answer but cannot
        // distinguish siblings that traded places.
        let unique = match &self.element {
            Some(element) => element.count == 1,
            None => self
                .dom
                .as_deref()
                .and_then(|dom| clast_browser_engine::from_page_json::<serde_json::Value>(dom).ok())
                .is_some_and(|anchor| anchor["lookalikes"] == 1),
        };
        if unique {
            capture_target(tab, self.pinned_revision, &self.pinned_ref)
        } else {
            capture_target(tab, revision, resolved)
        }
    }
}

pub(crate) fn capture_target(tab: &str, revision: u64, reference: &str) -> NoteCaptureTarget {
    NoteCaptureTarget::Element(format!("{tab}:{revision}:{reference}"))
}

/// A PNG and the capture that produced it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Png {
    pub(crate) bytes: Vec<u8>,
    pub(crate) revision: u64,
    pub(crate) capture: NoteCapture,
}

impl Png {
    pub(crate) fn new(shot: clast_browser_engine::Screenshot, target: NoteCaptureTarget) -> Self {
        Self {
            bytes: shot.png,
            revision: shot.revision,
            capture: NoteCapture {
                target,
                geometry: shot.geometry.map(|geometry| CaptureGeometry {
                    viewport: geometry.viewport,
                    crop: geometry.crop,
                    scale: geometry.scale,
                }),
            },
        }
    }
}

/// An element captured for a note, before the note keeps it.
pub(crate) struct Pinned {
    pub(crate) url: String,
    pub(crate) revision: u64,
    pub(crate) r#ref: String,
    pub(crate) label: Untrusted,
    /// Its semantic path, or else its DOM anchor.
    pub(crate) element: Option<Element>,
    pub(crate) dom: Option<String>,
    pub(crate) png: Option<Png>,
}

/// An element picked again for one request ([`NotePick`]).
struct Pick {
    shown: NotePick,
    element: Option<Element>,
    dom: Option<String>,
    png: std::sync::Arc<Png>,
    /// As [`Entry::hidden`], for its own texts.
    hidden: Vec<(String, String)>,
    /// The connection it was made on. Until it is sent, no other one learns
    /// of it, and it goes with that connection.
    conn: u64,
}

impl Pick {
    fn anchor(&self) -> Anchor {
        Anchor {
            element: self.element.clone(),
            dom: self.dom.clone(),
            url: self.shown.url.clone(),
            pinned_revision: self.shown.revision,
            pinned_ref: self.shown.r#ref.clone(),
            forgotten: false,
        }
    }
}

/// Which tab grants a note was sent to.
#[derive(Clone, Copy, Default)]
pub(crate) struct Sent {
    /// When the person last sent it to every agent that has the tab, by
    /// [`Notes::sends`]; 0 if they never did.
    at: u64,
    /// The claim whose code it last went with, by the same count.
    with: Option<u64>,
}

impl Sent {
    /// Whether it went to the grant that has what was sent after `sends`.
    pub(crate) fn reaches(self, sends: u64) -> bool {
        self.at > sends || self.with == Some(sends)
    }
}

struct Entry {
    note: Note,
    /// The engine's id of the note's tab.
    tab: String,
    element: Option<Element>,
    dom: Option<String>,
    pinned: Option<std::sync::Arc<Png>>,
    /// The pin is the source note's: a follow-up without a pick of its own.
    shares_pin: bool,
    /// The picks of its requests, reached by [`Note::pick`] and
    /// [`NoteRound::pick`].
    picks: Vec<Pick>,
    /// Those no reply took yet, one for each connection that made one.
    pending: Vec<Pick>,
    host_draft: bool,
    sent: Sent,
    /// One slot per round, including the current one. Reopening never
    /// duplicates the previous PNG, even when its answer stays visible.
    captures: Vec<Option<Png>>,
    /// Answer text by round. The stored Note keeps only the answer metadata.
    answers: Vec<Option<std::sync::Arc<str>>>,
    /// Bumped by changes that invalidate an in-flight answer capture.
    version: u64,
    /// Connections that received this revision without a precondition.
    legacy_readers: std::collections::HashSet<u64>,
    /// What an agent reads for a text of the page that would show it a
    /// password ([`Notes::hide`]), as it was hidden when the text was read:
    /// the tab can be closed since.
    hidden: Vec<(String, String)>,
}

impl Entry {
    fn answer_text(&self, round: Option<u64>) -> Option<&str> {
        let index = usize::try_from(round?.checked_sub(1)?).ok()?;
        self.answers.get(index)?.as_deref()
    }

    fn snapshot(&self) -> Note {
        let mut note = self.note.clone();
        let earlier = note
            .history
            .iter_mut()
            .filter_map(|round| round.answer.as_mut());
        for answer in earlier.chain(note.answer.iter_mut()) {
            answer.text = self
                .answer_text(answer.round)
                .expect("stored answer text")
                .into();
        }
        note
    }

    fn visible_to(&self, host: bool) -> bool {
        host || !self.host_draft
    }

    fn check_draft_access(&self, host: bool) -> Result<(), ErrorBody> {
        if !self.visible_to(host) {
            return Err(unknown(&self.note.note));
        }
        Ok(())
    }

    fn check_rounds(&self) -> Result<(), ErrorBody> {
        if self.captures.len() >= MAX_ROUNDS {
            return Err(ErrorBody {
                code: ErrorCode::NoteState,
                message: format!(
                    "This note has reached {MAX_ROUNDS} rounds. Start a new note instead."
                ),
            });
        }
        Ok(())
    }

    fn next_round(&mut self, text: Option<String>) -> Result<(), ErrorBody> {
        self.check_rounds()?;
        let round = self.captures.len() as u64;
        let answer = self
            .note
            .answer
            .as_ref()
            .filter(|a| a.round == Some(round))
            .cloned();
        self.note.history.push(NoteRound {
            round,
            request_revision: self.note.request_revision.expect("stored request"),
            text: self.note.text.clone(),
            pick: self.note.pick.clone(),
            status: self.note.status,
            screenshot: answer.as_ref().is_some_and(|a| a.screenshot),
            answer,
        });
        self.captures.push(None);
        self.answers.push(None);
        self.note.round = Some(round + 1);
        if let Some(text) = text {
            self.note.text = text;
            self.note.pick = None;
            self.note.answer = None;
        }
        self.note.status = NoteStatus::Open;
        self.advance_request();
        Ok(())
    }

    fn capture(&self, round: u64) -> Option<&Png> {
        let index = usize::try_from(round.checked_sub(1)?).ok()?;
        self.captures.get(index)?.as_ref()
    }

    fn advance_request(&mut self) {
        self.legacy_readers.clear();
        self.note.legacy_locked = false;
        self.note.request_revision = Some(self.note.request_revision.unwrap_or_default() + 1);
        self.version += 1;
    }

    fn require_revision(&self, expected: Option<u64>) -> Result<(), ErrorBody> {
        if expected.is_some() && expected == self.note.request_revision {
            return Ok(());
        }
        Err(ErrorBody {
            code: ErrorCode::NoteState,
            message: format!(
                "read notes again and use the current request_revision for {}",
                self.note.note
            ),
        })
    }

    fn anchor(&self) -> Anchor {
        Anchor {
            element: self.element.clone(),
            dom: self.dom.clone(),
            url: self.note.url.clone(),
            pinned_revision: self.note.revision,
            pinned_ref: self.note.r#ref.clone(),
            forgotten: false,
        }
    }

    /// The anchor of the element the current request is about.
    fn request_anchor(&self) -> Anchor {
        let current = self.note.pick.as_ref().map(|pick| pick.pick);
        (self.picks.iter())
            .find(|pick| Some(pick.shown.pick) == current)
            .map_or_else(|| self.anchor(), Pick::anchor)
    }

    /// Takes the pending pick of `conn`, which must be `wanted`; without one,
    /// drops it.
    fn take_pick(&mut self, wanted: Option<u64>, conn: u64) -> Result<Option<Pick>, ErrorBody> {
        let mine = self.pending.iter().position(|pick| pick.conn == conn);
        if let Some(wanted) = wanted
            && mine.is_none_or(|at| self.pending[at].shown.pick != wanted)
        {
            return Err(ErrorBody {
                code: ErrorCode::NoteState,
                message: format!(
                    "note {} no longer has pick {wanted}; pick again or send only the text",
                    self.note.note
                ),
            });
        }
        let mine = mine.map(|at| self.pending.remove(at));
        Ok(mine.filter(|_| wanted.is_some()))
    }

    fn image_bytes(&self) -> usize {
        // Linked drafts share their source pin for the entire workspace epoch.
        let picks = self.picks.iter().chain(&self.pending);
        self.pinned
            .iter()
            .filter(|_| !self.shares_pin)
            .chain(picks.map(|pick| &pick.png))
            .map(|png| png.as_ref())
            .chain(self.captures.iter().flatten())
            .map(|png| png.bytes.len())
            .sum()
    }
}

/// A workspace's notes in its current browser context.
#[derive(Default)]
pub(crate) struct Notes {
    epoch: u32,
    /// Never reset, so an expired note's id never names a newer note.
    next: u64,
    /// The same for picks.
    next_pick: u64,
    /// Counts what the person sent: a tab grant reaches only what came after
    /// its claim.
    sends: u64,
    items: Vec<Entry>,
}

/// The notes that go with a tab's code, named when it was made and handed
/// over when it is claimed ([`Notes::handover`], [`Notes::hand_over`]).
#[derive(Default)]
pub(crate) struct Handover {
    epoch: u32,
    notes: Vec<String>,
    /// How many of them were drafts then.
    pub(crate) drafts: u64,
}

/// What an answer needs to find the note's element again.
pub(crate) struct Target {
    pub(crate) tab: String,
    pub(crate) anchor: Anchor,
    version: u64,
}

pub(crate) type GroupIds = HashMap<String, String>;

/// The membership a group change had on either side of the mutation, without
/// note contents. A subscriber can read it after another mutation has run.
pub(crate) struct GroupChange {
    pub(crate) tab: String,
    members: Vec<GroupMember>,
}

struct GroupMember {
    id: String,
    before: Option<String>,
    group: Option<String>,
    sent: Sent,
}

impl GroupChange {
    /// Compare the readable members as well as the id the reader sees.
    pub(crate) fn affects(&self, reaches: impl Fn(&str, Sent) -> bool) -> bool {
        fn project<'a>(groups: HashMap<&'a str, Vec<&'a str>>) -> HashMap<&'a str, Vec<&'a str>> {
            groups
                .into_iter()
                .filter(|(_, members)| members.len() >= 2)
                .map(|(key, members)| {
                    let shown = if members.contains(&key) {
                        key
                    } else {
                        members[0]
                    };
                    (shown, members)
                })
                .collect()
        }

        let mut before: HashMap<_, Vec<_>> = HashMap::new();
        let mut after: HashMap<_, Vec<_>> = HashMap::new();
        for member in self.members.iter().filter(|m| reaches(&m.id, m.sent)) {
            if let Some(key) = member.before.as_deref() {
                before.entry(key).or_default().push(member.id.as_str());
            }
            if let Some(key) = member.group.as_deref() {
                after.entry(key).or_default().push(member.id.as_str());
            }
        }
        project(before) != project(after)
    }
}

impl Notes {
    /// Forgets the notes of an older context.
    fn at(&mut self, epoch: u32) {
        if self.epoch != epoch {
            self.epoch = epoch;
            self.items.clear();
        }
    }

    fn bytes(&self) -> usize {
        self.items.iter().map(Entry::image_bytes).sum()
    }

    /// Keeps a new draft. `note` names its client tab; `tab` is the
    /// engine's id for it.
    pub(crate) fn create(
        &mut self,
        epoch: u32,
        mut note: Note,
        tab: String,
        (element, dom): (Option<Element>, Option<String>),
        pinned: Option<std::sync::Arc<Png>>,
        host_draft: bool,
    ) -> Result<Note, ErrorBody> {
        self.at(epoch);
        if let Some(first) = note.group.take() {
            note.group = Some(self.group_of(epoch, &first, &note.url, &tab, host_draft)?);
        }
        let shares_pin = note.linked_to.is_some();
        let png = pinned
            .as_deref()
            .filter(|_| !shares_pin)
            .map_or(0, |p| p.bytes.len());
        if self.items.len() >= MAX_NOTES || self.bytes() + png > MAX_IMAGE_BYTES {
            return Err(limit());
        }
        self.next += 1;
        note.note = format!("n{}", self.next);
        note.status = NoteStatus::Draft;
        note.round = Some(1);
        note.pick = None;
        note.history.clear();
        note.request_revision = Some(1);
        note.legacy_locked = false;
        note.screenshot = pinned.is_some();
        note.answer = None;
        if let Some(group) = &note.group {
            let first = self.items.iter_mut().find(|e| e.note.note == *group);
            first.expect("a group has its first note").note.group = Some(group.clone());
        }
        self.items.push(Entry {
            note: note.clone(),
            tab,
            element,
            dom,
            pinned,
            shares_pin,
            picks: Vec::new(),
            pending: Vec::new(),
            host_draft,
            sent: Sent::default(),
            captures: vec![None],
            answers: vec![None],
            version: 0,
            legacy_readers: Default::default(),
            hidden: Vec::new(),
        });
        Ok(note)
    }

    /// The group a new draft on the page `url` of `tab` joins through the
    /// draft `id`: only what is sent together is one request.
    fn group_of(
        &mut self,
        epoch: u32,
        id: &str,
        url: &str,
        tab: &str,
        host: bool,
    ) -> Result<String, ErrorBody> {
        let e = self.entry(epoch, id)?;
        e.check_draft_access(host)?;
        if e.note.status != NoteStatus::Draft {
            return Err(ErrorBody {
                code: ErrorCode::NoteState,
                message: format!("note {id} was sent already; start a new group"),
            });
        }
        if e.tab != tab || !clast_browser_protocol::same_page(&e.note.url, url) {
            return Err(ErrorBody {
                code: ErrorCode::WrongPage,
                message: format!("note {id} is on another page; a group is about one page"),
            });
        }
        Ok(e.note.group.clone().unwrap_or_else(|| id.to_owned()))
    }

    pub(crate) fn link(
        &mut self,
        epoch: u32,
        ids: &[String],
    ) -> Result<(Vec<Note>, bool), ErrorBody> {
        if ids.len() > MAX_NOTES {
            return Err(ErrorBody {
                code: ErrorCode::NoteLimit,
                message: "too many note IDs for one link".into(),
            });
        }
        let named: std::collections::HashSet<_> = ids.iter().collect();
        if named.len() < 2 {
            return Err(ErrorBody {
                code: ErrorCode::BadRequest,
                message: "link at least two distinct notes".into(),
            });
        }
        self.at(epoch);
        let mut page = None;
        let mut group = None;
        for id in ids {
            let e = self
                .items
                .iter()
                .find(|e| e.note.note == *id)
                .ok_or_else(|| unknown(id))?;
            if !matches!(e.note.status, NoteStatus::Open | NoteStatus::Acknowledged) {
                let status = status_name(e.note.status);
                return Err(ErrorBody {
                    code: ErrorCode::NoteState,
                    message: format!(
                        "note {id} is {status}; only notes awaiting an answer can be linked"
                    ),
                });
            }
            let (tab, url) = *page.get_or_insert((&e.tab, &e.note.url));
            if &e.tab != tab || !clast_browser_protocol::same_page(&e.note.url, url) {
                return Err(ErrorBody {
                    code: ErrorCode::WrongPage,
                    message: format!("note {id} is on another tab or page"),
                });
            }
            if let Some(its) = &e.note.group
                && *group.get_or_insert(its) != its
            {
                return Err(ErrorBody {
                    code: ErrorCode::NoteState,
                    message: format!("note {id} belongs to another group"),
                });
            }
        }
        let group = group.cloned().unwrap_or_else(|| {
            self.items
                .iter()
                .find(|e| named.contains(&e.note.note))
                .expect("all named notes exist")
                .note
                .note
                .clone()
        });
        let mut changed = false;
        let notes = self
            .items
            .iter_mut()
            .filter_map(|e| {
                if e.note.group.as_ref() != Some(&group) {
                    if !named.contains(&e.note.note) {
                        return None;
                    }
                    e.note.group = Some(group.clone());
                    changed = true;
                }
                Some(e.snapshot())
            })
            .collect();
        Ok((notes, changed))
    }

    pub(crate) fn unlink(
        &mut self,
        epoch: u32,
        id: &str,
        host: bool,
    ) -> Result<(Vec<Note>, bool), ErrorBody> {
        let e = self.entry(epoch, id)?;
        e.check_draft_access(host)?;
        let Some(group) = e.note.group.take() else {
            return Ok((vec![e.snapshot()], false));
        };
        let mut remaining = self
            .items
            .iter()
            .filter(|e| e.note.group.as_ref() == Some(&group));
        let first = remaining.next().expect("a group had at least two notes");
        let kept = remaining.next().map(|_| {
            if group == id {
                first.note.note.clone()
            } else {
                group.clone()
            }
        });
        let notes = self
            .items
            .iter_mut()
            .filter_map(|e| {
                if e.note.group.as_ref() == Some(&group) {
                    e.note.group.clone_from(&kept);
                } else if e.note.note != id {
                    return None;
                }
                Some(e.snapshot())
            })
            .collect();
        Ok((notes, true))
    }

    pub(crate) fn group_ids(&mut self, epoch: u32) -> GroupIds {
        self.at(epoch);
        self.items
            .iter()
            .filter_map(|e| Some((e.note.note.clone(), e.note.group.clone()?)))
            .collect()
    }

    pub(crate) fn group_change(&self, mut before: GroupIds, affected: &[Note]) -> GroupChange {
        let tab = affected
            .first()
            .expect("a changed group has members")
            .tab
            .clone();
        let affected: HashSet<_> = affected.iter().map(|n| n.note.as_str()).collect();
        let members = self
            .items
            .iter()
            .filter(|e| e.visible_to(false) && affected.contains(e.note.note.as_str()))
            .map(|e| GroupMember {
                id: e.note.note.clone(),
                before: before.remove(&e.note.note),
                group: e.note.group.clone(),
                sent: e.sent,
            })
            .collect();
        GroupChange { tab, members }
    }

    /// Has [`Self::hide`] show the second text of a pair for the first in the
    /// note `id`.
    pub(crate) fn shows(&mut self, id: &str, pairs: impl IntoIterator<Item = (String, String)>) {
        if let Some(e) = self.items.iter_mut().find(|e| e.note.note == id) {
            for (text, shown) in pairs {
                e.hidden.retain(|(earlier, _)| *earlier != text);
                if text != shown {
                    e.hidden.push((text, shown));
                }
            }
            // A new answer replaces the one before.
            let note = &mut e.note;
            (e.hidden).retain(|(text, _)| page_texts(note).any(|kept| kept == text));
        }
    }

    /// The reply with `note`, a copy taken under the same lock, for a reader
    /// that `hides` keeps a password from.
    pub(crate) fn answer_with(&self, mut note: Note, hides: bool) -> Reply {
        if hides {
            self.hide(&mut note);
        }
        Reply::Note(Box::new(note))
    }

    /// The same with several.
    pub(crate) fn answer_with_all(&self, mut notes: Vec<Note>, hides: bool) -> Reply {
        if hides {
            notes.iter_mut().for_each(|note| self.hide(note));
        }
        Reply::Notes { notes }
    }

    fn hide(&self, note: &mut Note) {
        let kept = self.items.iter().find(|e| e.note.note == note.note);
        let hidden = kept.map_or(&[][..], |e| &e.hidden);
        for text in page_texts(note) {
            hide_text(text, hidden);
        }
    }

    /// Opens every draft, or only those on the client tab `tab`; returns
    /// them.
    pub(crate) fn send(&mut self, epoch: u32, tab: Option<&str>, host: bool) -> Vec<Note> {
        self.at(epoch);
        let which = |e: &Entry| (host || !e.host_draft) && tab.is_none_or(|tab| e.note.tab == tab);
        self.sends += 1;
        let sent = Sent {
            at: self.sends,
            with: None,
        };
        self.open_drafts(sent, which)
    }

    fn open_drafts(&mut self, sent: Sent, which: impl Fn(&Entry) -> bool) -> Vec<Note> {
        self.items
            .iter_mut()
            .filter(|e| e.note.status == NoteStatus::Draft && which(e))
            .map(|e| {
                e.note.status = NoteStatus::Open;
                e.host_draft = false;
                e.sent = sent;
                e.advance_request();
                e.snapshot()
            })
            .collect()
    }

    /// The notes of the client tab `tab` that a code hands over: its drafts
    /// of now, and what was sent there and no agent took on.
    pub(crate) fn handover(&self, tab: &str) -> Handover {
        let mut handover = Handover {
            epoch: self.epoch,
            ..Handover::default()
        };
        for note in self.items.iter().map(|e| &e.note).filter(|n| n.tab == tab) {
            if matches!(note.status, NoteStatus::Draft | NoteStatus::Open) {
                handover.notes.push(note.note.clone());
                handover.drafts += u64::from(note.status == NoteStatus::Draft);
            }
        }
        handover
    }

    /// Sends the drafts of `handover`, and its waiting notes again, to the
    /// claimant and to no other agent that has the tab. Returns how much was
    /// sent before, for [`Self::sent_on`], and the drafts it opened. A note of
    /// an older browser context, or one that moved on since, stays as it is.
    pub(crate) fn hand_over(&mut self, handover: &Handover) -> (u64, Vec<Note>) {
        let before = self.sends;
        // Each claim has a number of its own.
        self.sends += 1;
        if self.epoch != handover.epoch {
            return (before, Vec::new());
        }
        let named = |e: &Entry| handover.notes.contains(&e.note.note);
        let sent = Sent {
            at: 0,
            with: Some(before),
        };
        let opened = self.open_drafts(sent, named);
        for e in &mut self.items {
            if e.note.status == NoteStatus::Open && named(e) {
                e.sent.with = Some(before);
            }
        }
        (before, opened)
    }

    /// The client tab of note `id`, if it [reaches](Sent::reaches) the grant
    /// that has what was sent after `sends`.
    pub(crate) fn sent_on(&self, id: &str, sends: u64) -> Option<&str> {
        self.items
            .iter()
            .find(|e| e.note.note == id && e.sent.reaches(sends))
            .map(|e| e.note.tab.as_str())
    }

    /// What a grant can read now on a tab, for filtering a queued group change.
    pub(crate) fn sent_ids_on(&self, tab: &str, sends: u64) -> HashSet<&str> {
        self.items
            .iter()
            .filter(|e| e.note.tab == tab && e.visible_to(false) && e.sent.reaches(sends))
            .map(|e| e.note.note.as_str())
            .collect()
    }

    /// `reaches` as for [`Self::deliver_legacy`].
    pub(crate) fn list(
        &mut self,
        epoch: u32,
        drafts: bool,
        host: bool,
        reaches: impl Fn(&str, Sent) -> bool,
    ) -> Vec<Note> {
        self.at(epoch);
        self.items
            .iter()
            .filter(|e| reaches(&e.note.tab, e.sent))
            .filter(|e| drafts || e.note.status != NoteStatus::Draft)
            .filter(|e| e.visible_to(host))
            .map(|e| {
                let mut note = e.snapshot();
                self.project_group(
                    &mut note,
                    |n, sent| (drafts || n.status != NoteStatus::Draft) && reaches(&n.tab, sent),
                    host,
                );
                note
            })
            .collect()
    }

    /// Keep a group id only when the reader can see the note it names.
    pub(crate) fn project_group(
        &self,
        note: &mut Note,
        reads: impl Fn(&Note, Sent) -> bool,
        host: bool,
    ) {
        let Some(group) = &note.group else { return };
        let mut visible = self.items.iter().filter(|e| {
            e.note.group.as_ref() == Some(group) && e.visible_to(host) && reads(&e.note, e.sent)
        });
        let first = visible.next();
        note.group = match (first, visible.next()) {
            (Some(first), Some(second)) => {
                if first.note.note == *group
                    || second.note.note == *group
                    || visible.any(|e| e.note.note == *group)
                {
                    Some(group.clone())
                } else {
                    Some(first.note.note.clone())
                }
            }
            _ => None,
        };
    }

    /// Tells the person which of `notes`, as listed, are open while no shared
    /// tab's agent `reads` them.
    pub(crate) fn mark_unreached(&self, notes: &mut [Note], reads: impl Fn(&str, Sent) -> bool) {
        for note in notes.iter_mut().filter(|n| n.status == NoteStatus::Open) {
            let kept = self.items.iter().find(|e| e.note.note == note.note);
            note.unreached = kept.is_some_and(|e| !reads(&note.tab, e.sent));
        }
    }

    /// Sends the open note `id` to every agent that has its tab now.
    pub(crate) fn send_again(&mut self, epoch: u32, id: &str) -> Result<Note, ErrorBody> {
        let sends = self.sends + 1;
        let e = self.entry(epoch, id)?;
        check(&e.note, &[NoteStatus::Open], NoteStatus::Open)?;
        e.sent.at = sends;
        e.advance_request();
        let note = e.snapshot();
        self.sends = sends;
        Ok(note)
    }

    /// Old readers have no way to detect a later edit. Lock before returning
    /// the text, under the same mutex as the list snapshot.
    /// `reaches` tells which notes the reader gets, by their client tab and
    /// whom they were sent to.
    pub(crate) fn deliver_legacy(
        &mut self,
        epoch: u32,
        conn: u64,
        reaches: impl Fn(&str, Sent) -> bool,
    ) -> Vec<String> {
        self.at(epoch);
        self.items
            .iter_mut()
            .filter(|e| e.note.status != NoteStatus::Draft && reaches(&e.note.tab, e.sent))
            .filter_map(|e| {
                e.legacy_readers.insert(conn);
                let already_locked = std::mem::replace(&mut e.note.legacy_locked, true);
                (!already_locked).then(|| e.note.note.clone())
            })
            .collect()
    }

    pub(crate) fn delivered_revision(&mut self, epoch: u32, id: &str, conn: u64) -> Option<u64> {
        let e = self.entry(epoch, id).ok()?;
        e.note
            .request_revision
            .filter(|_| e.legacy_readers.contains(&conn))
    }

    pub(crate) fn disconnected(&mut self, conn: u64) {
        for entry in &mut self.items {
            entry.legacy_readers.remove(&conn);
            entry.pending.retain(|pick| pick.conn != conn);
        }
    }

    pub(crate) fn edit(
        &mut self,
        epoch: u32,
        id: &str,
        revision: u64,
        text: String,
        host: bool,
    ) -> Result<(Note, bool), ErrorBody> {
        let e = self.entry(epoch, id)?;
        e.check_draft_access(host)?;
        e.require_revision(Some(revision))?;
        if e.note.legacy_locked || !matches!(e.note.status, NoteStatus::Draft | NoteStatus::Open) {
            return Err(ErrorBody {
                code: ErrorCode::NoteState,
                message: format!(
                    "note {id} is no longer editable; keep the changes as a private follow-up"
                ),
            });
        }
        let changed = e.note.text != text;
        if changed {
            e.note.text = text;
            e.advance_request();
        }
        let publish = changed && e.note.status == NoteStatus::Open;
        let note = e.snapshot();
        if publish {
            self.sent_again(epoch, id)?;
        }
        Ok((note, publish))
    }

    /// The person sent note `id` once more, by an edit, a reply or a reopen:
    /// to those it went to.
    fn sent_again(&mut self, epoch: u32, id: &str) -> Result<(), ErrorBody> {
        let sends = self.sends + 1;
        let sent = &mut self.entry(epoch, id)?.sent;
        if sent.at > 0 {
            sent.at = sends;
        }
        self.sends = sends;
        Ok(())
    }

    /// Keeps `pinned` for the next reply or follow-up of `conn` to note `id`,
    /// in place of the one before.
    pub(crate) fn pick(
        &mut self,
        epoch: u32,
        id: &str,
        pinned: Pinned,
        hidden: Vec<(String, String)>,
        conn: u64,
        hides: bool,
    ) -> Result<NotePick, ErrorBody> {
        let png = pinned.png.expect("a pick has its capture");
        let earlier = self.entry(epoch, id)?.pending.iter();
        let freed: usize = (earlier.filter(|pick| pick.conn == conn))
            .map(|pick| pick.png.bytes.len())
            .sum();
        if self.bytes() - freed + png.bytes.len() > MAX_IMAGE_BYTES {
            return Err(limit());
        }
        self.next_pick += 1;
        let mut shown = NotePick {
            pick: self.next_pick,
            url: pinned.url,
            revision: pinned.revision,
            r#ref: pinned.r#ref,
            element: pinned.label,
        };
        let pending = &mut self.entry(epoch, id)?.pending;
        pending.retain(|pick| pick.conn != conn);
        pending.push(Pick {
            shown: shown.clone(),
            element: pinned.element,
            dom: pinned.dom,
            png: png.into(),
            hidden: hidden.clone(),
            conn,
        });
        if hides {
            pick_texts(&mut shown).for_each(|text| hide_text(text, &hidden));
        }
        Ok(shown)
    }

    pub(crate) fn discard_pick(
        &mut self,
        epoch: u32,
        id: &str,
        conn: u64,
    ) -> Result<(), ErrorBody> {
        self.entry(epoch, id)?.take_pick(None, conn).map(drop)
    }

    pub(crate) fn pick_image(
        &mut self,
        epoch: u32,
        id: &str,
        pick: u64,
        conn: u64,
    ) -> Result<Png, ErrorBody> {
        let e = self.entry(epoch, id)?;
        let own = e.pending.iter().filter(|pick| pick.conn == conn);
        (e.picks.iter().chain(own))
            .find(|kept| kept.shown.pick == pick)
            .map(|kept| (*kept.png).clone())
            .ok_or_else(|| ErrorBody {
                code: ErrorCode::NoteState,
                message: format!("note {id} has no pick {pick}"),
            })
    }

    pub(crate) fn follow_up(
        &mut self,
        epoch: u32,
        id: &str,
        text: String,
        pick: Option<u64>,
        (conn, host): (u64, bool),
    ) -> Result<Note, ErrorBody> {
        self.at(epoch);
        // Before it takes the pick, which the person could not get back.
        let full = self.items.len() >= MAX_NOTES;
        let e = self.entry(epoch, id)?;
        e.check_draft_access(host)?;
        if full {
            return Err(limit());
        }
        let mut note = e.note.clone();
        note.text = text;
        note.group = None;
        let tab = e.tab.clone();
        if let Some(pick) = e.take_pick(pick, conn)? {
            // Linked only once it is kept with a pin of its own.
            note.linked_to = None;
            note.url = pick.shown.url;
            note.revision = pick.shown.revision;
            note.r#ref = pick.shown.r#ref;
            note.element = pick.shown.element;
            let place = (pick.element, pick.dom);
            let new = self
                .create(epoch, note, tab, place, Some(pick.png), host)?
                .note;
            self.shows(&new, pick.hidden);
            let e = self.entry(epoch, &new)?;
            e.note.linked_to = Some(id.to_owned());
            return Ok(e.snapshot());
        }
        note.linked_to = Some(id.to_owned());
        let place = (e.element.clone(), e.dom.clone());
        let (pinned, hidden) = (e.pinned.clone(), e.hidden.clone());
        let note = self.create(epoch, note, tab, place, pinned, host)?;
        self.shows(&note.note, hidden);
        Ok(note)
    }

    pub(crate) fn reply(
        &mut self,
        epoch: u32,
        id: &str,
        revision: u64,
        text: String,
        pick: Option<u64>,
        conn: u64,
    ) -> Result<Note, ErrorBody> {
        let e = self.entry(epoch, id)?;
        e.require_revision(Some(revision))?;
        check(
            &e.note,
            &[NoteStatus::Answered, NoteStatus::Resolved],
            NoteStatus::Open,
        )?;
        e.check_rounds()?;
        // Its page is where the answer looks, and where the person is sent.
        let mut own = e.pending.iter().filter(|kept| kept.conn == conn);
        if own.any(|kept| {
            Some(kept.shown.pick) == pick
                && !clast_browser_protocol::same_page(&e.note.url, &kept.shown.url)
        }) {
            return Err(ErrorBody {
                code: ErrorCode::WrongPage,
                message: format!(
                    "the pick is on another page than note {id}; pick on its page, or make a new note of it"
                ),
            });
        }
        let pick = e.take_pick(pick, conn)?;
        e.next_round(Some(text))?;
        let mut hidden = Vec::new();
        if let Some(mut pick) = pick {
            e.note.pick = Some(pick.shown.clone());
            hidden = std::mem::take(&mut pick.hidden);
            e.picks.push(pick);
        }
        let note = e.snapshot();
        self.shows(id, hidden);
        self.sent_again(epoch, id)?;
        Ok(note)
    }

    pub(crate) fn acknowledge(
        &mut self,
        epoch: u32,
        id: &str,
        revision: Option<u64>,
    ) -> Result<(Note, bool), ErrorBody> {
        self.entry(epoch, id)?.require_revision(revision)?;
        self.step(epoch, id, &[NoteStatus::Open], NoteStatus::Acknowledged)
    }

    fn entry(&mut self, epoch: u32, id: &str) -> Result<&mut Entry, ErrorBody> {
        self.at(epoch);
        self.items
            .iter_mut()
            .find(|e| e.note.note == id)
            .ok_or_else(|| unknown(id))
    }

    /// The client tab of a note, for the reload notice of its answer.
    pub(crate) fn client_tab(&mut self, epoch: u32, id: &str) -> Option<String> {
        self.entry(epoch, id).ok().map(|e| e.note.tab.clone())
    }

    /// Moves the note to `to` when its status is one of `from`. Returns
    /// the note and whether its status changed.
    pub(crate) fn step(
        &mut self,
        epoch: u32,
        id: &str,
        from: &[NoteStatus],
        to: NoteStatus,
    ) -> Result<(Note, bool), ErrorBody> {
        let e = self.entry(epoch, id)?;
        if e.note.status == to && to == NoteStatus::Acknowledged {
            return Ok((e.snapshot(), false));
        }
        check(&e.note, from, to)?;
        if to == NoteStatus::Open {
            e.next_round(None)?;
        } else {
            e.note.status = to;
            e.version += 1;
        }
        let note = e.snapshot();
        if to == NoteStatus::Open {
            self.sent_again(epoch, id)?;
        }
        Ok((note, true))
    }

    /// Where an answer must look for the note's element; fails when the
    /// note cannot be answered now.
    pub(crate) fn target(
        &mut self,
        epoch: u32,
        id: &str,
        revision: Option<u64>,
    ) -> Result<Target, ErrorBody> {
        let e = self.entry(epoch, id)?;
        e.require_revision(revision)?;
        if e.note.status == NoteStatus::Open {
            return Err(ErrorBody {
                code: ErrorCode::NoteState,
                message: format!(
                    "acknowledge note {id} at its current request_revision before answering"
                ),
            });
        }
        check(&e.note, ANSWERABLE, NoteStatus::Answered)?;
        Ok(Target {
            tab: e.tab.clone(),
            anchor: e.request_anchor(),
            version: e.version,
        })
    }

    /// Note `id`, if it has this answer and the element was found.
    pub(crate) fn answered(
        &mut self,
        epoch: u32,
        id: &str,
        revision: Option<u64>,
        text: &str,
    ) -> Option<Note> {
        let e = self.entry(epoch, id).ok()?;
        e.require_revision(revision).ok()?;
        let same = e
            .note
            .answer
            .as_ref()
            .is_some_and(|a| !a.element_missing && e.answer_text(a.round) == Some(text));
        (e.note.status == NoteStatus::Answered && same).then(|| e.snapshot())
    }

    /// `person` as `host` for [`Self::list`].
    pub(crate) fn marker(
        &mut self,
        epoch: u32,
        id: &str,
        tab: &str,
        person: bool,
    ) -> Option<Anchor> {
        let entry = self.entry(epoch, id).ok()?;
        entry.check_draft_access(person).ok()?;
        (entry.tab == tab).then(|| entry.anchor())
    }

    /// Fails for a draft of the person's as for a note that does not exist.
    pub(crate) fn check_sent(&mut self, epoch: u32, id: &str) -> Result<(), ErrorBody> {
        self.entry(epoch, id)?.check_draft_access(false)
    }

    /// Records an answer and its capture, unless the note changed since
    /// `target` was read.
    pub(crate) fn answer(
        &mut self,
        epoch: u32,
        id: &str,
        target: &Target,
        mut answer: NoteAnswer,
        png: Png,
    ) -> Result<Note, ErrorBody> {
        self.at(epoch);
        let total = self.bytes();
        let text = std::mem::take(&mut answer.text);
        let shared = self
            .items
            .iter()
            .flat_map(|e| e.answers.iter().flatten())
            .find(|kept| kept.as_ref() == text)
            .cloned()
            .unwrap_or_else(|| text.into());
        let e = self.entry(epoch, id)?;
        if e.version != target.version {
            return Err(ErrorBody {
                code: ErrorCode::NoteState,
                message: format!(
                    "note {id} changed while its capture ran; list the notes and answer again"
                ),
            });
        }
        let slot = e.captures.last_mut().expect("current round");
        let old = slot.as_ref().map_or(0, |p| p.bytes.len());
        answer.round = e.note.round;
        answer.screenshot = total - old + png.bytes.len() <= MAX_IMAGE_BYTES;
        *slot = answer.screenshot.then_some(png);
        *e.answers.last_mut().expect("current round") = Some(shared);
        e.note.answer = Some(answer);
        e.note.status = NoteStatus::Answered;
        e.version += 1;
        Ok(e.snapshot())
    }

    pub(crate) fn round_image(
        &mut self,
        epoch: u32,
        id: &str,
        round: u64,
    ) -> Result<Png, ErrorBody> {
        let e = self.entry(epoch, id)?;
        e.capture(round)
            .filter(|_| round < e.captures.len() as u64)
            .cloned()
            .ok_or_else(|| ErrorBody {
                code: ErrorCode::NoteState,
                message: format!("note {id} has no archived capture for round {round}"),
            })
    }

    pub(crate) fn image(
        &mut self,
        epoch: u32,
        id: &str,
        which: NoteImage,
    ) -> Result<Png, ErrorBody> {
        let e = self.entry(epoch, id)?;
        let image = match which {
            NoteImage::Pinned => e.pinned.as_deref(),
            NoteImage::Answer => e.note.answer.as_ref().and_then(|a| e.capture(a.round?)),
        };
        image.cloned().ok_or_else(|| ErrorBody {
            code: ErrorCode::NoteState,
            message: match which {
                NoteImage::Pinned => format!("note {id} was pinned without a screenshot"),
                NoteImage::Answer => format!("note {id} has no answer capture"),
            },
        })
    }
}

fn hide_text(text: &mut String, hidden: &[(String, String)]) {
    if let Some((_, shown)) = hidden.iter().find(|(from, _)| from == text) {
        text.clone_from(shown);
    }
}

/// What a note has of the page: its addresses and its elements.
fn page_texts(note: &mut Note) -> impl Iterator<Item = &mut String> {
    let earlier = (note.history.iter_mut()).map(|r| (&mut r.answer, &mut r.pick));
    let rounds = earlier.chain([(&mut note.answer, &mut note.pick)]);
    let element = &mut note.element;
    rounds
        .flat_map(|(answer, pick)| {
            let answer = answer.iter_mut().map(|a| &mut a.url);
            answer.chain(pick.iter_mut().flat_map(pick_texts))
        })
        .chain([&mut note.url, &mut element.origin, &mut element.text])
}

fn pick_texts(pick: &mut NotePick) -> impl Iterator<Item = &mut String> {
    let element = &mut pick.element;
    [&mut pick.url, &mut element.origin, &mut element.text].into_iter()
}

fn unknown(id: &str) -> ErrorBody {
    ErrorBody {
        code: ErrorCode::UnknownNote,
        message: format!(
            "no note {id} in this workspace: it expired with the browser context, or is another workspace's"
        ),
    }
}

/// Statuses an agent may answer from; answering again replaces the answer.
const ANSWERABLE: &[NoteStatus] = &[NoteStatus::Acknowledged, NoteStatus::Answered];

fn check(note: &Note, from: &[NoteStatus], to: NoteStatus) -> Result<(), ErrorBody> {
    if from.contains(&note.status) {
        return Ok(());
    }
    let status = |s: NoteStatus| serde_json::to_value(s).unwrap_or_default();
    let hint = if note.status == NoteStatus::Draft {
        "; the person has not sent it yet"
    } else {
        ""
    };
    Err(ErrorBody {
        code: ErrorCode::NoteState,
        message: format!(
            "note {} is {}, so it cannot become {}{hint}",
            note.note,
            status(note.status),
            status(to)
        ),
    })
}

fn status_name(status: NoteStatus) -> &'static str {
    match status {
        NoteStatus::Draft => "draft",
        NoteStatus::Open => "open",
        NoteStatus::Acknowledged => "acknowledged",
        NoteStatus::Answered => "answered",
        NoteStatus::Resolved => "resolved",
        NoteStatus::Unknown => "unknown",
    }
}

fn limit() -> ErrorBody {
    ErrorBody {
        code: ErrorCode::NoteLimit,
        message: format!(
            "this workspace holds its most notes ({MAX_NOTES}) or note images ({} MiB)",
            MAX_IMAGE_BYTES >> 20
        ),
    }
}

/// One snapshot line: its indent, the line without attributes or value
/// (`- button "Save"`), and its ref if it has one. Names and values are
/// JSON-quoted, so brackets inside quotes are page text, never attributes.
fn parse(line: &str) -> (usize, &str, Option<&str>) {
    let indent = line.len() - line.trim_start().len();
    let line = line.trim_start();
    let (mut quoted, mut escaped) = (false, false);
    let mut key_end = None;
    for (i, c) in line.char_indices() {
        if quoted {
            match (escaped, c) {
                (true, _) => escaped = false,
                (false, '\\') => escaped = true,
                (false, '"') => quoted = false,
                _ => {}
            }
            continue;
        }
        match c {
            '"' => quoted = true,
            ':' if line[i..].starts_with(": ") => {
                key_end.get_or_insert(i);
                break;
            }
            '[' if line[..i].ends_with(' ') => {
                let end = *key_end.get_or_insert(i - 1);
                if let Some(rest) = line[i..].strip_prefix("[ref=") {
                    return (indent, &line[..end], rest.split(']').next());
                }
            }
            _ => {}
        }
    }
    (indent, &line[..key_end.unwrap_or(line.len())], None)
}

/// Each element with a ref in `snapshot`: its ref, the hash of its path
/// and its own line. The root (the document, whose name is its title) is
/// left out of paths, so retitling the page moves no element.
fn elements(snapshot: &str) -> Vec<(&str, [u8; 32], &str)> {
    let mut ancestors: Vec<(usize, &str)> = Vec::new();
    let mut out = Vec::new();
    for line in snapshot.lines().filter(|l| !l.trim().is_empty()) {
        let (indent, key, r) = parse(line);
        while ancestors.last().is_some_and(|(i, _)| *i >= indent) {
            ancestors.pop();
        }
        if let Some(r) = r {
            let mut path = Sha256::new();
            for (_, a) in ancestors.iter().filter(|(i, _)| *i > 0) {
                path.update(a.as_bytes());
                path.update(b"\n");
            }
            path.update(key.as_bytes());
            out.push((r, path.finalize().into(), key));
        }
        ancestors.push((indent, key));
    }
    out
}

/// `line` cut to [`MAX_LINE`] for display.
fn shown(mut line: String) -> String {
    if line.len() > MAX_LINE {
        let mut cut = MAX_LINE;
        while !line.is_char_boundary(cut) {
            cut -= 1;
        }
        line.truncate(cut);
        line.push_str(" …");
    }
    line
}

/// Where the element behind `r` is in `snapshot`.
pub(crate) fn locate(snapshot: &str, r: &str) -> Option<Element> {
    let all = elements(snapshot);
    let (at, &(_, path, key)) = all.iter().enumerate().find(|(_, (got, ..))| *got == r)?;
    let same = |(_, p, _): &&(&str, [u8; 32], &str)| *p == path;
    Some(Element {
        line: shown(key.to_owned()),
        path,
        nth: all[..at].iter().filter(same).count(),
        count: all.iter().filter(same).count(),
    })
}

/// The ref the element has in `snapshot`: `None` when nothing is on its
/// path, or a different number of elements is, so it cannot be told apart.
pub(crate) fn find(snapshot: &str, element: &Element) -> Option<String> {
    find_in(&elements(snapshot), element)
}

fn find_in(snapshot: &[(&str, [u8; 32], &str)], element: &Element) -> Option<String> {
    let on_path: Vec<&str> = snapshot
        .iter()
        .filter(|(_, p, _)| *p == element.path)
        .map(|(r, ..)| *r)
        .collect();
    if on_path.len() != element.count {
        return None;
    }
    on_path.get(element.nth).map(|r| (*r).to_owned())
}

/// The markers `snapshot` names, and the notes whose element only a DOM
/// anchor can find there, with that anchor.
pub(crate) fn markers<'a>(
    snapshot: &clast_browser_engine::PageSnapshot,
    targets: &'a [(String, Anchor)],
) -> Markers<'a> {
    let elements = elements(&snapshot.text);
    let mut by_dom = Vec::new();
    let mut elsewhere = Vec::new();
    let markers = targets
        .iter()
        .filter_map(|(note, anchor)| {
            if !anchor.on_page(snapshot) {
                elsewhere.push(note.clone());
                return None;
            }
            if let Some(dom) = anchor.dom_at(snapshot) {
                by_dom.push((note.as_str(), dom));
                return None;
            }
            // A picked or hidden element can be absent from the snapshot
            // while its pinned ref still names a connected element.
            let r#ref = anchor
                .element
                .as_ref()
                .and_then(|element| find_in(&elements, element))
                .or_else(|| anchor.pinned_at(snapshot.revision))?;
            Some(clast_browser_engine::MarkerTarget {
                note: note.clone(),
                r#ref,
                ..Default::default()
            })
        })
        .collect();
    Markers {
        markers,
        by_dom,
        elsewhere,
    }
}

/// Where a tab's note markers go in one snapshot.
pub(crate) struct Markers<'a> {
    /// Markers found by the snapshot path or the pinned ref.
    pub(crate) markers: Vec<clast_browser_engine::MarkerTarget>,
    /// Notes whose element the engine must find by its DOM anchor.
    pub(crate) by_dom: Vec<(&'a str, &'a str)>,
    /// Notes pinned on another page than the snapshot's.
    pub(crate) elsewhere: Vec<String>,
}

/// A note's label for an element only the picker named, from its DOM
/// anchor (#822): its role or else its tag, its accessible name or else a
/// slice of its text, and the heading or labelled ancestor it is under, as
/// `div "Project settings" under heading "Projects"`. Names are JSON-quoted,
/// as in snapshot lines.
pub(crate) fn dom_label(anchor: &str) -> Option<String> {
    let v: serde_json::Value = clast_browser_engine::from_page_json(anchor).ok()?;
    let text = |v: &serde_json::Value| {
        v.as_str()
            .filter(|t| !t.is_empty())
            .map(|t| serde_json::Value::from(t).to_string())
    };
    let tag = v.get("tag")?.as_str()?;
    let mut label = v["role"].as_str().unwrap_or(tag).to_owned();
    if let Some(name) = text(&v["name"]).or_else(|| text(&v["text"])) {
        label = format!("{label} {name}");
    }
    let context = &v["context"];
    if let (Some(kind), Some(name)) = (context["kind"].as_str(), text(&context["text"])) {
        label = format!("{label} under {kind} {name}");
    }
    Some(shown(label))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE: &str = "- document \"Shop\"\n  - heading \"Cart\" [level=1]\n  - button \"Save\" [ref=e2]\n  - button \"Save \\\" [ref=e9]\" [ref=e3]\n  - button \"Save\" [ref=e4]\n  - textbox \"Name\" [ref=e5]: \"a [ref=e7]\"\n";

    #[test]
    fn an_element_is_its_line_and_its_place_among_lines_like_it() {
        let second = locate(PAGE, "e4").unwrap();
        assert_eq!(second.line, "- button \"Save\"");
        assert_eq!((second.nth, second.count), (1, 2));
        // Brackets in quoted page text are never a ref.
        assert_eq!(locate(PAGE, "e9"), None);
        assert_eq!(locate(PAGE, "e7"), None);
        assert_eq!(
            locate(PAGE, "e3").unwrap().line,
            "- button \"Save \\\" [ref=e9]\""
        );
        assert_eq!(locate(PAGE, "e5").unwrap().line, "- textbox \"Name\"");
        assert_eq!(locate(PAGE, "e1"), None);
    }

    #[test]
    fn a_unique_label_can_move_to_another_live_element() {
        let page = "- button \"Save\" [ref=e1]\n- button \"Archive\" [ref=e2]\n";
        let anchor = Anchor {
            element: locate(page, "e1"),
            dom: None,
            url: "http://a/".into(),
            pinned_revision: 2,
            pinned_ref: "e1".into(),
            forgotten: false,
        };
        let swapped = clast_browser_engine::PageSnapshot {
            held: None,
            text: "- button \"Save\" [ref=e2]\n- button \"Archive\" [ref=e1]\n".into(),
            url: anchor.url.clone(),
            revision: 2,
        };
        let resolved = anchor.answer_ref(&swapped).unwrap();
        assert_eq!(resolved, "e2");
        let pinned = capture_target("t1", 2, "e1");
        assert_ne!(
            anchor.capture_target("t1", swapped.revision, &resolved),
            pinned
        );
        assert_eq!(anchor.capture_target("t1", 3, &resolved), pinned);
    }

    #[test]
    fn ordinal_matches_do_not_prove_capture_identity() {
        let anchor = Anchor {
            element: locate(PAGE, "e2"),
            dom: None,
            url: "http://a/".into(),
            pinned_revision: 2,
            pinned_ref: "e2".into(),
            forgotten: false,
        };
        let swapped = clast_browser_engine::PageSnapshot {
            held: None,
            text: PAGE
                .replace("e2", "temp")
                .replace("e4", "e2")
                .replace("temp", "e4"),
            url: anchor.url.clone(),
            revision: 2,
        };
        let resolved = anchor.answer_ref(&swapped).unwrap();
        assert_eq!(resolved, "e4");
        let pinned = capture_target("t1", 2, "e2");
        assert_ne!(
            anchor.capture_target("t1", swapped.revision, &resolved),
            pinned
        );
        assert_ne!(anchor.capture_target("t1", 3, "e2"), pinned);
        assert_eq!(anchor.capture_target("t1", 2, "e2"), pinned);
    }

    #[test]
    fn an_element_is_found_again_under_its_new_ref() {
        let element = locate(PAGE, "e4").unwrap();
        let after = "- document \"Shop, edited\"\n  - button \"Save\" [ref=e10]\n  - button \"Save\" [ref=e11]\n";
        assert_eq!(find(after, &element).as_deref(), Some("e11"));
        let one_left = "- document \"Shop\"\n  - button \"Save\" [ref=e10]\n";
        assert_eq!(find(one_left, &element), None, "cannot tell which is left");
    }

    /// Review R3 on #664: a lookalike in another group is not the element.
    #[test]
    fn a_lookalike_under_another_parent_is_not_the_element() {
        let page = "- document \"Checkout\"\n  - group \"Billing\"\n    - button \"Save\" [ref=e1]\n  - group \"Shipping\"\n    - button \"Save\" [ref=e2]\n";
        let billing = locate(page, "e1").unwrap();
        assert_eq!(billing.count, 1);
        let moved = "- document \"Checkout\"\n  - group \"Shipping\"\n    - button \"Save\" [ref=e5]\n  - group \"Billing\"\n    - button \"Save\" [ref=e6]\n";
        assert_eq!(find(moved, &billing).as_deref(), Some("e6"));
        let removed = "- document \"Checkout\"\n  - group \"Billing\"\n  - group \"Shipping\"\n    - button \"Save\" [ref=e5]\n";
        assert_eq!(find(removed, &billing), None);
    }

    #[test]
    fn a_picked_element_is_labelled_from_its_dom() {
        let label = |anchor: &str| dom_label(anchor).unwrap();
        assert_eq!(
            label(
                r#"{"tag":"div","text":"Project settings","context":{"kind":"heading","text":"Projects"}}"#
            ),
            r#"div "Project settings" under heading "Projects""#
        );
        assert_eq!(
            label(r#"{"tag":"span","text":"","context":{"kind":"nav","text":"Main \"menu\""}}"#),
            r#"span under nav "Main \"menu\"""#
        );
        assert_eq!(
            label(r#"{"tag":"canvas","text":"","context":null}"#),
            "canvas"
        );
        assert_eq!(
            label(
                r#"{"tag":"div","text":"Archive","context":null,"role":"menu","name":"Options"}"#
            ),
            r#"menu "Options""#
        );
        assert_eq!(dom_label("not json"), None);
    }

    /// `anchor.js` cuts text at 64 UTF-16 units; a cut through an emoji
    /// leaves half its pair, which `JSON.stringify` writes as an escape.
    #[test]
    fn a_label_cut_inside_an_emoji_is_kept() {
        let text = format!("{}\\ud83d", "a".repeat(63));
        let anchor = format!(r#"{{"tag":"p","text":"{text}","context":null}}"#);
        assert_eq!(
            dom_label(&anchor).as_deref(),
            Some(format!("p \"{}\u{FFFD}\"", "a".repeat(63)).as_str())
        );
    }

    #[test]
    fn a_dom_anchor_is_used_only_after_the_pinned_revision_on_its_origin() {
        let at = |url: &str, revision| clast_browser_engine::PageSnapshot {
            held: None,
            url: url.into(),
            text: String::new(),
            revision,
        };
        let anchor = Anchor {
            element: None,
            dom: Some("{}".into()),
            url: "http://a/x".into(),
            pinned_revision: 2,
            pinned_ref: "e4".into(),
            forgotten: false,
        };
        let page = |revision| at("http://a/x", revision);
        assert_eq!(
            anchor.dom_at(&page(2)),
            None,
            "the pinned ref still names it"
        );
        assert_eq!(anchor.dom_at(&page(3)), Some("{}"));
        let forgotten = Anchor {
            element: None,
            dom: Some("{}".into()),
            url: "http://a/x".into(),
            pinned_ref: "e4".into(),
            pinned_revision: 2,
            forgotten: true,
        };
        assert_eq!(forgotten.dom_at(&page(2)), Some("{}"));
        assert_eq!(anchor.dom_at(&at("http://b/x", 3)), None, "another site");
        let semantic = Anchor {
            element: locate(PAGE, "e2"),
            ..anchor
        };
        assert_eq!(
            semantic.dom_at(&page(3)),
            None,
            "the snapshot path comes first"
        );
    }

    /// #950: a note pinned on another page gets no marker, even where a
    /// lookalike element is there, and is reported elsewhere.
    #[test]
    fn a_note_from_another_page_is_elsewhere_not_marked() {
        let snapshot = |url: &str| clast_browser_engine::PageSnapshot {
            held: None,
            url: url.into(),
            text: PAGE.into(),
            revision: 3,
        };
        let anchor = Anchor {
            element: locate(PAGE, "e2"),
            dom: None,
            url: "http://a/settings?tab=projects".into(),
            pinned_revision: 1,
            pinned_ref: "e2".into(),
            forgotten: false,
        };
        let targets = [("n1".to_owned(), anchor)];
        let other = markers(&snapshot("http://a/backlog/ME-1"), &targets);
        assert!(other.markers.is_empty(), "no lookalike marker");
        assert_eq!(other.elsewhere, ["n1"]);
        let back = markers(&snapshot("http://a/settings?tab=projects#x"), &targets);
        assert_eq!(back.markers.len(), 1, "the marker reattaches");
        assert!(back.elsewhere.is_empty());
    }

    #[test]
    fn a_long_name_is_cut_for_display_but_still_matches() {
        let name = "x".repeat(MAX_LINE * 4);
        let page = format!("- document\n  - button \"{name}\" [ref=e1]\n");
        let element = locate(&page, "e1").unwrap();
        assert!(element.line.len() <= MAX_LINE + 4, "{}", element.line.len());
        let again = format!("- document\n  - button \"{name}\" [ref=e8]\n");
        assert_eq!(find(&again, &element).as_deref(), Some("e8"));
    }

    fn draft(notes: &mut Notes, epoch: u32) -> Note {
        let note = Note {
            note: String::new(),
            round: None,
            history: vec![],
            linked_to: None,
            group: None,
            request_revision: None,
            legacy_locked: false,
            tab: "t1".into(),
            url: "http://a/".into(),
            revision: 1,
            r#ref: "e2".into(),
            element: clast_browser_protocol::Untrusted {
                origin: "http://a".into(),
                nonce: "n".into(),
                text: "- button \"Save\"".into(),
            },
            text: "too small".into(),
            pick: None,
            status: NoteStatus::Open,
            unreached: false,
            screenshot: false,
            answer: None,
        };
        let element = locate(PAGE, "e2").unwrap();
        notes
            .create(epoch, note, "t1".into(), (Some(element), None), None, true)
            .unwrap()
    }

    fn answer(revision: u64) -> NoteAnswer {
        NoteAnswer {
            round: None,
            screenshot: true,
            text: "bigger now".into(),
            url: "http://a/".into(),
            revision,
            element_missing: false,
        }
    }

    fn png(bytes: impl Into<Vec<u8>>, revision: u64) -> Png {
        Png {
            bytes: bytes.into(),
            revision,
            capture: NoteCapture {
                target: capture_target("t1", 1, "e1"),
                geometry: None,
            },
        }
    }

    #[test]
    fn answer_text_is_shared_across_members_and_survives_a_new_round() {
        let mut notes = Notes::default();
        let first = draft(&mut notes, 0).note;
        let second = draft(&mut notes, 0).note;
        notes.send(0, None, true);
        notes.link(0, &[first.clone(), second.clone()]).unwrap();
        for id in [&first, &second] {
            notes.acknowledge(0, id, Some(2)).unwrap();
            let target = notes.target(0, id, Some(2)).unwrap();
            notes
                .answer(0, id, &target, answer(1), png([1], 1))
                .unwrap();
        }
        let text = |e: &Entry| e.answers[0].as_ref().unwrap().clone();
        assert!(std::sync::Arc::ptr_eq(
            &text(&notes.items[0]),
            &text(&notes.items[1])
        ));
        let next = notes
            .reply(0, &first, 2, "a follow-up".into(), None, 1)
            .unwrap();
        assert_eq!(next.history[0].answer.as_ref().unwrap().text, "bigger now");
        let other = notes.answered(0, &second, Some(2), "bigger now").unwrap();
        assert_eq!(other.answer.unwrap().text, "bigger now");
    }

    #[test]
    fn a_sent_link_rejects_the_first_invalid_member_without_changing_any() {
        let make = |notes: &mut Notes, tab: &str, url: &str| {
            let mut note = draft(notes, 0);
            note.tab = tab.into();
            note.url = url.into();
            let entry = notes.entry(0, &note.note).unwrap();
            entry.tab = note.tab.clone();
            entry.note.url.clone_from(&note.url);
            note.note
        };
        let mut notes = Notes::default();
        let first = make(&mut notes, "t1", "http://a/settings?view=one#form");
        let same = make(&mut notes, "t1", "http://a/settings?view=one&utm_source=x");
        let other_tab = make(&mut notes, "t2", "http://a/settings?view=one");
        let other_page = make(&mut notes, "t1", "http://a/settings?view=two");
        let answered = make(&mut notes, "t1", "http://a/settings?view=one");
        let resolved = make(&mut notes, "t1", "http://a/settings?view=one");
        notes.send(0, None, true);
        let private = make(&mut notes, "t1", "http://a/settings?view=one");
        notes.acknowledge(0, &answered, Some(2)).unwrap();
        let target = notes.target(0, &answered, Some(2)).unwrap();
        notes
            .answer(0, &answered, &target, answer(1), png([1], 1))
            .unwrap();
        notes
            .step(0, &resolved, &[NoteStatus::Open], NoteStatus::Resolved)
            .unwrap();

        for (invalid, code, why) in [
            ("n999", ErrorCode::UnknownNote, "workspace"),
            (&private, ErrorCode::NoteState, "draft"),
            (&answered, ErrorCode::NoteState, "answered"),
            (&resolved, ErrorCode::NoteState, "resolved"),
            (&other_tab, ErrorCode::WrongPage, "tab"),
            (&other_page, ErrorCode::WrongPage, "page"),
        ] {
            let error = notes
                .link(
                    0,
                    &[first.clone(), same.clone(), invalid.into(), "n998".into()],
                )
                .unwrap_err();
            assert_eq!(error.code, code);
            assert!(
                error.message.contains(invalid) && error.message.contains(why),
                "{error:?}"
            );
            assert!(
                notes
                    .list(0, true, true, |_, _| true)
                    .iter()
                    .all(|n| n.group.is_none())
            );
        }
        for too_few in [
            vec![],
            vec![first.clone()],
            vec![first.clone(), first.clone()],
        ] {
            assert_eq!(
                notes.link(0, &too_few).unwrap_err().code,
                ErrorCode::BadRequest
            );
        }
        let (linked, changed) = notes
            .link(0, &[same, first.clone(), first.clone()])
            .unwrap();
        assert!(changed);
        assert!(
            linked
                .iter()
                .all(|note| note.group.as_ref() == Some(&first))
        );
    }

    #[test]
    fn a_link_caps_the_number_of_ids_before_deduplicating() {
        let mut notes = Notes::default();
        let first = draft(&mut notes, 0).note;
        let second = draft(&mut notes, 0).note;
        notes.send(0, None, true);
        let mut too_many = vec![first; MAX_NOTES];
        too_many.push(second);
        assert_eq!(
            notes.link(0, &too_many).unwrap_err().code,
            ErrorCode::NoteLimit
        );
    }

    #[test]
    fn linking_keeps_the_existing_group_and_refuses_a_second_group() {
        let mut notes = Notes::default();
        let ids: Vec<_> = (0..5).map(|_| draft(&mut notes, 0).note).collect();
        notes.send(0, None, true);
        notes.acknowledge(0, &ids[0], Some(2)).unwrap();
        let before = notes.list(0, false, true, |_, _| true);
        notes.link(0, &ids[1..3]).unwrap();
        notes.link(0, &ids[3..5]).unwrap();
        let grouped = notes.list(0, false, true, |_, _| true);
        let error = notes
            .link(0, &[ids[0].clone(), ids[2].clone(), ids[4].clone()])
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::NoteState);
        assert!(error.message.contains(&ids[4]) && error.message.contains("group"));
        assert_eq!(notes.list(0, false, true, |_, _| true), grouped);

        let (linked, changed) = notes.link(0, &ids[..2]).unwrap();
        assert!(changed);
        let expected = before[..3]
            .iter()
            .cloned()
            .map(|mut n| {
                n.group = Some(ids[1].clone());
                n
            })
            .collect::<Vec<_>>();
        assert_eq!(linked, expected);
        assert_eq!(notes.link(0, &ids[..2]).unwrap(), (expected, false));
    }

    #[test]
    fn unlinking_the_first_member_keeps_history_and_rekeys_or_dissolves_the_group() {
        let mut notes = Notes::default();
        let ids: Vec<_> = (0..3).map(|_| draft(&mut notes, 0).note).collect();
        notes.send(0, None, true);
        notes.link(0, &ids).unwrap();
        let id = &ids[0];
        notes.acknowledge(0, id, Some(2)).unwrap();
        let target = notes.target(0, id, Some(2)).unwrap();
        notes
            .answer(0, id, &target, answer(1), png([1], 1))
            .unwrap();
        notes
            .step(0, id, &[NoteStatus::Answered], NoteStatus::Open)
            .unwrap();
        notes
            .step(0, id, &[NoteStatus::Open], NoteStatus::Resolved)
            .unwrap();
        let mut before = notes.list(0, false, true, |_, _| true).remove(0);
        before.group = None;
        let (former, changed) = notes.unlink(0, id, true).unwrap();
        assert!(changed);
        assert_eq!(former[0], before);
        assert!(
            former[1..]
                .iter()
                .all(|note| note.group.as_ref() == Some(&ids[1]))
        );
        assert_eq!(notes.image(0, id, NoteImage::Answer).unwrap().bytes, [1]);
        let (former, changed) = notes.unlink(0, &ids[2], true).unwrap();
        assert!(changed && former.iter().all(|note| note.group.is_none()));
        assert!(!notes.unlink(0, &ids[2], true).unwrap().1);
        assert_eq!(
            notes.unlink(0, "n999", true).unwrap_err().code,
            ErrorCode::UnknownNote
        );
    }

    #[test]
    fn a_note_moves_through_its_loop_and_refuses_skipped_steps() {
        let mut notes = Notes::default();
        let n = draft(&mut notes, 0);
        assert_eq!(n.status, NoteStatus::Draft);
        assert!(
            notes.list(0, false, true, |_, _| true).is_empty(),
            "drafts stay with the person"
        );
        let ack = &[NoteStatus::Open];
        let err = notes.step(0, &n.note, ack, NoteStatus::Acknowledged);
        assert_eq!(err.unwrap_err().code, ErrorCode::NoteState);
        assert!(
            notes.target(0, &n.note, Some(1)).is_err(),
            "a draft has no answer"
        );

        assert_eq!(notes.send(0, None, true).len(), 1);
        assert!(notes.send(0, None, true).is_empty(), "sent once");
        let (_, changed) = notes
            .step(0, &n.note, ack, NoteStatus::Acknowledged)
            .unwrap();
        assert!(changed);
        let (_, changed) = notes
            .step(0, &n.note, ack, NoteStatus::Acknowledged)
            .unwrap();
        assert!(!changed, "acknowledging twice is harmless");
        let target = notes.target(0, &n.note, Some(2)).unwrap();
        let answered = notes
            .answer(0, &n.note, &target, answer(2), png([1, 2], 2))
            .unwrap();
        assert_eq!(answered.status, NoteStatus::Answered);
        assert_eq!(
            notes.image(0, &n.note, NoteImage::Answer).unwrap().revision,
            2
        );
        let err = notes.image(0, &n.note, NoteImage::Pinned).unwrap_err();
        assert_eq!(err.code, ErrorCode::NoteState);
    }

    #[test]
    fn a_code_hands_notes_to_its_claimant_alone() {
        let mut notes = Notes::default();
        let listed = |notes: &mut Notes, claim: u64| {
            let listed = notes.list(0, false, false, |_, sent| sent.reaches(claim));
            listed.into_iter().map(|n| n.note).collect::<Vec<_>>()
        };
        let sent = draft(&mut notes, 0).note;
        notes.send(0, None, true);
        // This one also has the tab, and claims after that.
        let (other, _) = notes.hand_over(&Handover::default());
        let private = draft(&mut notes, 0).note;
        let handover = notes.handover("t1");
        assert_eq!(handover.drafts, 1);
        let (claimant, opened) = notes.hand_over(&handover);
        assert_eq!(opened.len(), 1);
        assert_eq!(listed(&mut notes, claimant), [&*sent, &*private]);
        assert!(listed(&mut notes, other).is_empty());

        // An edit goes to those the note went to.
        let revision = opened[0].request_revision.unwrap();
        notes
            .edit(0, &private, revision, "larger".into(), true)
            .unwrap();
        assert!(notes.sent_on(&private, claimant).is_some());
        assert!(notes.sent_on(&private, other).is_none());

        // The next claim takes the place of the last.
        let (next, _) = notes.hand_over(&notes.handover("t1"));
        assert_eq!(listed(&mut notes, next), [&*sent, &*private]);
        assert!(listed(&mut notes, claimant).is_empty());
        // Even one with no notes shares no number with another.
        assert_ne!(notes.hand_over(&Handover::default()).0, next);
    }

    /// The person's app gets the notes as they are kept.
    #[test]
    fn an_agent_reads_what_hides_a_password_in_every_round() {
        let mut notes = Notes::default();
        let id = draft(&mut notes, 0).note;
        let pair = |text: &str, shown: &str| (text.to_owned(), shown.to_owned());
        let label = pair("- button \"Save\"", "- button \"[secret]\"");
        notes.shows(&id, [pair("http://a/", "http://[secret]/"), label]);
        notes.send(0, None, true);
        let ack = &[NoteStatus::Open];
        notes.step(0, &id, ack, NoteStatus::Acknowledged).unwrap();
        let target = notes.target(0, &id, Some(2)).unwrap();
        let answered = notes.answer(0, &id, &target, answer(2), png([1], 2));
        let asked = answered.unwrap().request_revision.unwrap();
        notes
            .reply(0, &id, asked, "again".into(), None, PERSON)
            .unwrap();
        let linked = notes
            .follow_up(0, &id, "other".into(), None, (PERSON, true))
            .unwrap()
            .note;

        let kept = notes.list(0, true, true, |_, _| true);
        assert_eq!(kept.len(), 2);
        for mut note in kept {
            assert_eq!(note.url, "http://a/");
            notes.hide(&mut note);
            assert_eq!(note.url, "http://[secret]/", "{}", note.note);
            assert_eq!(note.element.text, "- button \"[secret]\"");
            assert_eq!(note.element.origin, "http://a");
            if note.note != linked {
                let round = note.history[0].answer.as_ref().unwrap();
                assert_eq!(round.url, "http://[secret]/");
            }
        }
        // An answer that is replaced takes what hides it along.
        notes.step(0, &id, ack, NoteStatus::Acknowledged).unwrap();
        for i in 0..3 {
            let asked = notes.items[0].note.request_revision;
            let target = notes.target(0, &id, asked).unwrap();
            let url = format!("http://a/?q={i}");
            let next = NoteAnswer {
                url: url.clone(),
                ..answer(3)
            };
            let note = notes.answer(0, &id, &target, next, png([1], 3)).unwrap();
            notes.shows(&id, [(url.clone(), "http://a/?q=[secret]".to_owned())]);
            let reply = |hides| format!("{:?}", notes.answer_with(note.clone(), hides));
            assert!(reply(false).contains(&url));
            assert!(!reply(true).contains(&url));
        }
        assert_eq!(notes.items[0].hidden.len(), 3);
    }

    /// A draft that was sent and answered at request revision 2.
    fn answered(notes: &mut Notes) -> String {
        let id = draft(notes, 0).note;
        notes.send(0, None, true);
        notes.acknowledge(0, &id, Some(2)).unwrap();
        let target = notes.target(0, &id, Some(2)).unwrap();
        notes
            .answer(0, &id, &target, answer(2), png([1], 2))
            .unwrap();
        id
    }

    /// Two connections.
    const PERSON: u64 = 5;
    const AGENT: u64 = 4;

    fn pick(notes: &mut Notes, id: &str, r: &str, conn: u64) -> u64 {
        pick_on(notes, id, r, conn, "http://a/#open")
    }

    fn pick_on(notes: &mut Notes, id: &str, r: &str, conn: u64, url: &str) -> u64 {
        let pinned = Pinned {
            url: url.into(),
            revision: 2,
            r#ref: r.into(),
            label: Untrusted {
                origin: "http://a".into(),
                nonce: "n".into(),
                text: format!("- menuitem \"{r}\""),
            },
            element: None,
            dom: None,
            png: Some(png(r, 2)),
        };
        let hidden = vec![(url.into(), "http://a/#[secret]".into())];
        let picked = notes.pick(0, id, pinned, hidden, conn, false);
        picked.unwrap().pick
    }

    #[test]
    fn a_pick_belongs_to_one_request_and_keeps_the_first_element() {
        let mut notes = Notes::default();
        let id = answered(&mut notes);
        let first = notes.items[0].note.clone();
        let replaced = pick(&mut notes, &id, "e7", PERSON);
        let menu = pick(&mut notes, &id, "e8", PERSON);
        assert_eq!(notes.items[0].note, first, "nothing is sent yet");
        assert!(notes.pick_image(0, &id, replaced, PERSON).is_err());
        let stale = notes.reply(0, &id, 2, "look".into(), Some(replaced), PERSON);
        assert_eq!(stale.unwrap_err().code, ErrorCode::NoteState);
        assert_eq!(notes.items[0].note, first);

        let reply = notes.reply(0, &id, 2, "look".into(), Some(menu), PERSON);
        let reply = reply.unwrap();
        assert_eq!(reply.pick.as_ref().unwrap().r#ref, "e8");
        assert_eq!((&reply.r#ref, &reply.url), (&first.r#ref, &first.url));
        assert_eq!(reply.history[0].pick, None);
        notes.acknowledge(0, &id, Some(3)).unwrap();
        let target = notes.target(0, &id, Some(3)).unwrap();
        assert_eq!(target.anchor.pinned_ref, "e8", "its answer shows the menu");
        let marker = notes.marker(0, &id, "t1", true).unwrap();
        assert_eq!(marker.pinned_ref, first.r#ref, "the badge stays");
        notes
            .answer(0, &id, &target, answer(3), png([3], 3))
            .unwrap();

        // Asked again, it is about the menu; the next text is not.
        let (reopened, _) = notes
            .step(0, &id, &[NoteStatus::Answered], NoteStatus::Open)
            .unwrap();
        assert_eq!(reopened.pick, reply.pick);
        assert_eq!(reopened.history[1].pick, reply.pick);
        notes.acknowledge(0, &id, Some(4)).unwrap();
        let target = notes.target(0, &id, Some(4)).unwrap();
        notes
            .answer(0, &id, &target, answer(4), png([4], 4))
            .unwrap();
        let next = notes.reply(0, &id, 4, "fine".into(), None, PERSON).unwrap();
        assert_eq!(next.pick, None);
        assert_eq!(next.history[2].pick, reply.pick);
        assert_eq!(notes.pick_image(0, &id, menu, AGENT).unwrap(), png("e8", 2));

        let mut read = next.clone();
        notes.hide(&mut read);
        let shown = &read.history[1].pick.as_ref().unwrap().url;
        assert_eq!(shown, "http://a/#[secret]");
    }

    #[test]
    fn a_pick_on_another_page_only_starts_a_new_note() {
        let mut notes = Notes::default();
        let id = answered(&mut notes);
        let other = pick_on(&mut notes, &id, "e7", PERSON, "http://a/other");
        let refused = notes.reply(0, &id, 2, "look".into(), Some(other), PERSON);
        assert_eq!(refused.unwrap_err().code, ErrorCode::WrongPage);
        let new = notes.follow_up(0, &id, "look".into(), Some(other), (PERSON, true));
        assert_eq!(new.unwrap().url, "http://a/other", "the refusal kept it");
    }

    #[test]
    fn a_refused_follow_up_keeps_the_pick() {
        let mut notes = Notes::default();
        let id = answered(&mut notes);
        while notes.items.len() < MAX_NOTES {
            draft(&mut notes, 0);
        }
        let mine = pick(&mut notes, &id, "e7", PERSON);
        let refused = notes.follow_up(0, &id, "look".into(), Some(mine), (PERSON, true));
        assert_eq!(refused.unwrap_err().code, ErrorCode::NoteLimit);
        assert!(notes.pick_image(0, &id, mine, PERSON).is_ok());
    }

    #[test]
    fn a_pick_is_private_to_its_writer_until_it_is_sent() {
        let mut notes = Notes::default();
        let id = answered(&mut notes);
        let mine = pick(&mut notes, &id, "e7", PERSON);
        assert!(notes.pick_image(0, &id, mine, AGENT).is_err());
        pick(&mut notes, &id, "e8", AGENT);
        notes.discard_pick(0, &id, AGENT).unwrap();
        let theirs = notes.reply(0, &id, 2, "x".into(), Some(mine), AGENT);
        assert!(theirs.is_err());
        assert_eq!(
            notes.pick_image(0, &id, mine, PERSON).unwrap(),
            png("e7", 2),
            "an agent cannot drop it"
        );
        notes.disconnected(AGENT);
        assert!(notes.pick_image(0, &id, mine, PERSON).is_ok());
        notes.disconnected(PERSON);
        assert!(notes.pick_image(0, &id, mine, PERSON).is_err());
        let mine = pick(&mut notes, &id, "e7", PERSON);
        notes
            .reply(0, &id, 2, "only text".into(), None, PERSON)
            .unwrap();
        assert!(notes.pick_image(0, &id, mine, PERSON).is_err());
        assert_eq!(notes.bytes(), 1, "its picture goes with it");
    }

    #[test]
    fn a_follow_up_on_a_pick_has_a_pin_of_its_own() {
        let mut notes = Notes::default();
        let id = answered(&mut notes);
        notes.items[0].pinned = Some(png([7], 1).into());
        let menu = pick(&mut notes, &id, "e7", PERSON);
        let before = notes.bytes();
        let new = notes
            .follow_up(0, &id, "another issue".into(), Some(menu), (PERSON, true))
            .unwrap();
        assert_eq!(new.linked_to.as_ref(), Some(&id));
        assert_eq!((&*new.r#ref, new.revision, new.pick), ("e7", 2, None));
        assert!(new.screenshot);
        let pinned = notes.image(0, &new.note, NoteImage::Pinned).unwrap();
        assert_eq!(pinned, png("e7", 2));
        assert_eq!(notes.bytes(), before);
        assert_eq!(notes.items[0].note.status, NoteStatus::Answered);
        assert!(notes.items[0].note.pick.is_none());
    }

    #[test]
    fn a_linked_draft_shares_the_pin_even_at_the_image_limit() {
        let mut notes = Notes::default();
        let id = draft(&mut notes, 0).note;
        notes.items[0].pinned = Some(png(vec![7; MAX_IMAGE_BYTES], 1).into());
        notes.items[0].note.screenshot = true;
        let separate = notes
            .follow_up(0, &id, "different".into(), None, (PERSON, true))
            .unwrap();
        assert!(separate.screenshot);
        assert_eq!(notes.bytes(), MAX_IMAGE_BYTES);
        assert_eq!(
            notes
                .image(0, &separate.note, NoteImage::Pinned)
                .unwrap()
                .bytes
                .len(),
            MAX_IMAGE_BYTES
        );
    }

    #[test]
    fn image_limit_keeps_the_answer_text() {
        let mut notes = Notes::default();
        let id = draft(&mut notes, 0).note;
        notes.send(0, None, true);
        notes.acknowledge(0, &id, Some(2)).unwrap();
        let target = notes.target(0, &id, Some(2)).unwrap();
        notes
            .answer(0, &id, &target, answer(1), png(vec![0; MAX_IMAGE_BYTES], 1))
            .unwrap();
        notes
            .reply(0, &id, 2, "second".into(), None, PERSON)
            .unwrap();
        notes.acknowledge(0, &id, Some(3)).unwrap();
        let target = notes.target(0, &id, Some(3)).unwrap();
        let saved = notes
            .answer(0, &id, &target, answer(2), png([1], 2))
            .unwrap();
        let saved = saved.answer.unwrap();
        assert_eq!(saved.text, "bigger now");
        assert!(!saved.screenshot);
        assert_eq!(notes.bytes(), MAX_IMAGE_BYTES);
        assert!(notes.image(0, &id, NoteImage::Answer).is_err());
        let kept = notes.answered(0, &id, Some(3), &saved.text).unwrap();
        assert_eq!(kept.answer.as_ref(), Some(&saved));
        let next = notes.reply(0, &id, 3, "more".into(), None, PERSON).unwrap();
        assert!(next.history[0].screenshot);
        assert_eq!(
            notes.items[0].capture(1).unwrap().bytes.len(),
            MAX_IMAGE_BYTES
        );
        assert!(!next.history[1].screenshot);
        assert_eq!(next.history[1].answer.as_ref(), Some(&saved));
        assert!(notes.round_image(0, &id, 2).is_err());
        assert_eq!(notes.bytes(), MAX_IMAGE_BYTES);
    }

    #[test]
    fn a_repeated_answer_retries_an_element_that_was_missing() {
        let mut notes = Notes::default();
        let id = draft(&mut notes, 0).note;
        notes.send(0, None, true);
        notes.acknowledge(0, &id, Some(2)).unwrap();
        let target = notes.target(0, &id, Some(2)).unwrap();
        let mut missing = answer(1);
        missing.element_missing = true;
        let text = missing.text.clone();
        notes.answer(0, &id, &target, missing, png([1], 1)).unwrap();
        assert!(notes.answered(0, &id, Some(2), &text).is_none());

        let target = notes.target(0, &id, Some(2)).unwrap();
        let saved = notes
            .answer(0, &id, &target, answer(1), png([2], 1))
            .unwrap();
        assert_eq!(notes.answered(0, &id, Some(2), &text), Some(saved));
    }

    #[test]
    fn archived_answers_keep_their_own_png_and_reject_late_writes() {
        let mut notes = Notes::default();
        let id = draft(&mut notes, 0).note;
        notes.send(0, None, true);
        notes.acknowledge(0, &id, Some(2)).unwrap();
        let first = notes.target(0, &id, Some(2)).unwrap();
        notes
            .answer(0, &id, &first, answer(7), png([7], 7))
            .unwrap();
        let late = notes.target(0, &id, Some(2)).unwrap();
        let reply = notes.reply(0, &id, 2, "next".into(), None, PERSON).unwrap();
        assert!(reply.answer.is_none());
        assert_eq!(reply.history[0].status, NoteStatus::Answered);
        assert!(
            notes
                .reply(0, &id, 2, "duplicate".into(), None, PERSON)
                .is_err()
        );
        notes.acknowledge(0, &id, Some(3)).unwrap();
        let second = notes.target(0, &id, Some(3)).unwrap();
        let mut newer = answer(8);
        newer.text = "updated".into();
        notes.answer(0, &id, &second, newer, png([8], 8)).unwrap();
        assert!(notes.answer(0, &id, &late, answer(9), png([9], 9)).is_err());
        assert!(
            notes
                .reply(0, &id, 2, "stale".into(), None, PERSON)
                .is_err()
        );
        let (opened, _) = notes
            .step(0, &id, &[NoteStatus::Answered], NoteStatus::Open)
            .unwrap();
        assert_eq!(opened.round, Some(3));
        assert_eq!(opened.answer.as_ref().unwrap().round, Some(2));
        assert_eq!(opened.history[1].text, "next");
        assert_eq!(notes.bytes(), 2);
        assert_eq!(notes.image(0, &id, NoteImage::Answer).unwrap().bytes, [8]);
        for round in [0, 3, u64::MAX] {
            assert!(notes.round_image(0, &id, round).is_err());
        }
        assert_eq!(notes.round_image(0, &id, 1).unwrap(), png([7], 7));
        assert_eq!(notes.round_image(0, &id, 2).unwrap(), png([8], 8));
        let separate = notes
            .follow_up(0, &id, "different".into(), None, (PERSON, true))
            .unwrap();
        assert_eq!(separate.linked_to.as_ref(), Some(&id));
        assert!(separate.history.is_empty());
        assert_eq!(separate.round, Some(1));
        assert_eq!(notes.list(0, false, true, |_, _| true), [opened]);
    }

    #[test]
    fn full_thread_rejects_a_reply_without_changing_the_last_round() {
        let mut notes = Notes::default();
        let id = draft(&mut notes, 0).note;
        notes.send(0, None, true);
        for i in 1..=MAX_ROUNDS {
            let (resolved, _) = notes
                .step(0, &id, &[NoteStatus::Open], NoteStatus::Resolved)
                .unwrap();
            let result = notes.reply(
                0,
                &id,
                resolved.request_revision.unwrap(),
                format!("request {i}"),
                None,
                PERSON,
            );
            if i == MAX_ROUNDS {
                assert_eq!(result.unwrap_err().code, ErrorCode::NoteState);
                assert_eq!(notes.list(0, false, true, |_, _| true), [resolved]);
            } else {
                assert_eq!(result.unwrap().history.len(), i);
            }
        }
    }

    /// #358: a group is what the person sends together about one page.
    #[test]
    fn a_draft_joins_only_a_group_of_drafts_on_its_page() {
        let mut notes = Notes::default();
        let first = draft(&mut notes, 0);
        let join = |notes: &mut Notes, group: &str, url: &str, tab: &str, host| {
            let note = Note {
                group: Some(group.into()),
                url: url.into(),
                ..first.clone()
            };
            notes.create(0, note, tab.into(), (None, None), None, host)
        };
        let second = join(&mut notes, &first.note, "http://a/#part", "t1", true).unwrap();
        // Through any member, also the first is in it now.
        let third = join(&mut notes, &second.note, "http://a/", "t1", true).unwrap();
        let groups: Vec<_> = (notes.list(0, true, true, |_, _| true).into_iter())
            .map(|n| n.group.unwrap())
            .collect();
        assert_eq!(groups, [&*first.note; 3]);

        let refused = [
            join(&mut notes, "n9", "http://a/", "t1", true),
            join(&mut notes, &first.note, "http://a/other", "t1", true),
            join(&mut notes, &first.note, "http://a/", "t2", true),
            // An agent learns nothing of the person's draft.
            join(&mut notes, &first.note, "http://a/", "t1", false),
        ];
        let codes = refused.map(|r| r.unwrap_err().code);
        use ErrorCode::{UnknownNote, WrongPage};
        assert_eq!(codes, [UnknownNote, WrongPage, WrongPage, UnknownNote]);

        // A follow-up is about one element.
        let own = notes.follow_up(0, &third.note, "this one".into(), None, (PERSON, true));
        assert_eq!(own.unwrap().group, None);
        notes.send(0, None, true);
        let late = join(&mut notes, &first.note, "http://a/", "t1", true);
        assert_eq!(late.unwrap_err().code, ErrorCode::NoteState);
        assert_eq!(notes.items.len(), 4, "a refused note is not kept");
    }

    /// #955: Send on one tab leaves another tab's drafts with the person.
    #[test]
    fn sending_one_tab_keeps_the_other_tabs_drafts() {
        let mut notes = Notes::default();
        let on_t1 = draft(&mut notes, 0);
        let on_t2 = draft(&mut notes, 0);
        notes.items[1].note.tab = "t2".into();
        let sent = notes.send(0, Some("t2"), true);
        assert_eq!(
            sent.iter().map(|n| &n.note).collect::<Vec<_>>(),
            [&on_t2.note]
        );
        let listed = notes.list(0, true, true, |_, _| true);
        assert_eq!(listed[0].note, on_t1.note);
        assert_eq!(listed[0].status, NoteStatus::Draft, "t1's draft stays");
        assert_eq!(notes.send(0, None, true).len(), 1, "no tab sends the rest");
    }

    /// Review R5 on #664: a capture that outlived a reopen does not undo it.
    #[test]
    fn an_answer_whose_note_changed_meanwhile_is_refused() {
        let mut notes = Notes::default();
        let n = draft(&mut notes, 0);
        notes.send(0, None, true);
        notes.acknowledge(0, &n.note, Some(2)).unwrap();
        let first = notes.target(0, &n.note, Some(2)).unwrap();
        let second = notes.target(0, &n.note, Some(2)).unwrap();
        notes
            .answer(0, &n.note, &second, answer(2), png([1], 2))
            .unwrap();
        notes
            .step(0, &n.note, &[NoteStatus::Answered], NoteStatus::Open)
            .unwrap();
        let err = notes
            .answer(0, &n.note, &first, answer(2), png([1], 2))
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::NoteState);
        assert_eq!(
            notes.list(0, false, true, |_, _| true)[0].status,
            NoteStatus::Open
        );
    }

    /// Review R4 on #664: an expired id never names a newer note.
    #[test]
    fn notes_expire_with_their_context_and_their_ids_stay_retired() {
        let mut notes = Notes::default();
        let old = draft(&mut notes, 0);
        assert_eq!(notes.list(1, true, true, |_, _| true), []);
        let err = notes.step(1, &old.note, &[NoteStatus::Draft], NoteStatus::Open);
        assert_eq!(err.unwrap_err().code, ErrorCode::UnknownNote);
        let new = draft(&mut notes, 1);
        assert_ne!(new.note, old.note);
        let err = notes.step(1, &old.note, &[NoteStatus::Draft], NoteStatus::Open);
        assert_eq!(err.unwrap_err().code, ErrorCode::UnknownNote);
    }
}
