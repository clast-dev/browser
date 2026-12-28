//! Notes a person pins on a page for the workspace's agents (feature
//! `unstable-notes`). Unstable: this module changes without notice until
//! notes leave the SDK (#535).

use crate::{
    Client, Error, MarkerOutline, Note, NoteClaims, NoteImage, NoteMarkers, NotePick, NoteStatus,
    Op, Reply, Result, Screenshot, StreamTransport, Tab, unexpected,
};

impl Client {
    /// Creates, sends, answers and shows notes.
    pub fn notes(&mut self) -> Notes<'_> {
        Notes(self)
    }
}

/// Works with the workspace's notes; from [`Client::notes`]. Each call uses
/// the handle up: `client.notes().list_notes(..)`.
///
/// Unstable (feature `unstable-notes`): this changes without notice until
/// notes leave the SDK.
pub struct Notes<'a>(&'a mut Client);

impl NoteClaims {
    /// Opens one agent's note claims stream on `client`'s connection under
    /// `holder`, the name the person sees. Needs the `events` capability.
    pub async fn open(mut client: Client, holder: &str) -> Result<NoteClaims> {
        if let Some(mux) = client.stream_client()? {
            return mux.note_claims(holder).await;
        }
        let holder = holder.to_owned();
        client.done(Op::NoteClaims { holder }).await?;
        Ok(NoteClaims::new(StreamTransport::V3(
            client.into_sequential(),
        )))
    }
}

impl Notes<'_> {
    /// Pins a draft note on the element behind `r`, a ref from the tab's
    /// snapshot or picker at `revision`. With `screenshot`, the service
    /// keeps a PNG of the element ([`NoteImage::Pinned`]). Agents see the
    /// note only after [`Notes::send_notes`].
    pub async fn create_note(
        self,
        tab: &Tab,
        r: &str,
        revision: u64,
        text: &str,
        screenshot: bool,
    ) -> Result<Note> {
        self.create(tab, r, revision, text, screenshot, None).await
    }

    /// Like [`Notes::create_note`], in one group with the draft `first` on
    /// the same page: one request about several elements ([`Note::group`]).
    /// An older service pins it without a group.
    pub async fn create_grouped_note(
        self,
        first: &str,
        tab: &Tab,
        r: &str,
        revision: u64,
        text: &str,
        screenshot: bool,
    ) -> Result<Note> {
        self.create(tab, r, revision, text, screenshot, Some(first))
            .await
    }

    async fn create(
        self,
        tab: &Tab,
        r: &str,
        revision: u64,
        text: &str,
        screenshot: bool,
        group: Option<&str>,
    ) -> Result<Note> {
        self.note(Op::NoteCreate {
            tab: tab.0.clone(),
            r#ref: r.to_owned(),
            revision,
            text: text.to_owned(),
            screenshot,
            group: group.map(str::to_owned),
        })
        .await
    }

    /// Sends every draft note to the workspace's agents; returns them.
    pub async fn send_notes(self) -> Result<Vec<Note>> {
        self.notes(Op::NoteSend { tab: None }).await
    }

    /// Sends only the drafts pinned on `tab`; returns them.
    pub async fn send_tab_notes(self, tab: &Tab) -> Result<Vec<Note>> {
        self.notes(Op::NoteSend {
            tab: Some(tab.0.clone()),
        })
        .await
    }

    /// The workspace's notes, oldest first. Only the host can include
    /// drafts created by the host, even when `drafts` is true.
    pub async fn list_notes(self, drafts: bool) -> Result<Vec<Note>> {
        self.notes(Op::NoteList {
            drafts,
            revisions: true,
        })
        .await
    }

    /// Save exactly the draft or waiting request the person read.
    pub async fn edit_note(self, note: &str, request_revision: u64, text: &str) -> Result<Note> {
        self.note(Op::NoteEdit {
            note: note.into(),
            request_revision,
            text: text.into(),
        })
        .await
    }

    /// Preserve unsent edits as a separate draft on the original target.
    pub async fn follow_up_note(self, note: &str, text: &str) -> Result<Note> {
        self.follow_up_note_on(note, text, None).await
    }

    /// Like [`Notes::follow_up_note`], on the element of `pick`
    /// ([`Notes::pick_for_note`]) if there is one.
    pub async fn follow_up_note_on(
        self,
        note: &str,
        text: &str,
        pick: Option<u64>,
    ) -> Result<Note> {
        self.note(Op::NoteFollowUp {
            note: note.into(),
            text: text.into(),
            pick,
        })
        .await
    }

    /// Captures the element behind `r`, a ref from the snapshot or picker of
    /// the note's tab at `revision`, as it is now, for a reply not sent yet.
    /// Only its writer sees the pick until [`Notes::reply_note_on`] or
    /// [`Notes::follow_up_note_on`] takes it. The next one
    /// replaces it, and it goes with this connection.
    pub async fn pick_for_note(
        self,
        note: &str,
        tab: &Tab,
        r: &str,
        revision: u64,
    ) -> Result<NotePick> {
        let op = Op::NotePick {
            note: note.into(),
            tab: tab.0.clone(),
            r#ref: r.into(),
            revision,
        };
        match self.0.request(op).await? {
            Reply::NotePick(pick) => Ok(pick),
            other => Err(unexpected(other)),
        }
    }

    /// Forgets the pick no reply took, if there is one.
    pub async fn discard_note_pick(self, note: &str) -> Result<()> {
        self.0.done(Op::NotePickDiscard { note: note.into() }).await
    }

    /// The PNG of a pick of this note, sent or the caller's own.
    pub async fn note_pick_image(self, note: &str, pick: u64) -> Result<Screenshot> {
        self.capture(Op::NotePickImage {
            note: note.into(),
            pick,
        })
        .await
    }

    /// Pick up this revision before acting. Refresh the list on a conflict.
    pub async fn acknowledge_note_at(self, note: &str, request_revision: u64) -> Result<Note> {
        self.note(Op::NoteAckAt {
            note: note.into(),
            request_revision,
        })
        .await
    }

    /// Answer only the revision picked up by the agent.
    pub async fn answer_note_at(
        self,
        note: &str,
        request_revision: u64,
        text: &str,
    ) -> Result<Note> {
        self.note(Op::NoteAnswerAt {
            note: note.into(),
            request_revision,
            text: text.into(),
        })
        .await
    }

    /// [`Notes::acknowledge_note_at`] for each `(note, request_revision)`.
    /// One the service refuses does not stop the others. Fails as a whole
    /// only when the connection does.
    pub async fn acknowledge_notes_at(self, notes: &[(String, u64)]) -> Result<Vec<Result<Note>>> {
        let mut results = Vec::new();
        for (note, revision) in notes {
            let taken = Notes(self.0).acknowledge_note_at(note, *revision).await;
            results.push(refused_alone(taken)?);
        }
        Ok(results)
    }

    /// [`Notes::answer_note_at`] with one text for each `(note,
    /// request_revision)`, one capture after the other. One the service
    /// refuses does not stop the others. A note that already has this answer
    /// to this request keeps it, so a call that failed in part can be
    /// repeated.
    pub async fn answer_notes_at(
        self,
        notes: &[(String, u64)],
        text: &str,
    ) -> Result<Vec<Result<Note>>> {
        let before = Notes(self.0).list_notes(false).await?;
        let mut results = Vec::new();
        for (note, revision) in notes {
            let answered = before.iter().find(|n| {
                n.note == *note
                    && n.request_revision == Some(*revision)
                    && n.status == NoteStatus::Answered
                    && n.answer.as_ref().is_some_and(|a| a.text == text)
            });
            results.push(match answered {
                Some(kept) => Ok(kept.clone()),
                None => {
                    let answer = Notes(self.0).answer_note_at(note, *revision, text).await;
                    refused_alone(answer)?
                }
            });
        }
        Ok(results)
    }

    /// Shows this set of notes on the tab. Pass an empty slice to clear it.
    pub async fn set_note_markers(self, tab: &Tab, note_ids: &[String]) -> Result<NoteMarkers> {
        self.set_note_markers_outlined(tab, note_ids, None).await
    }

    /// Like [`Notes::set_note_markers`], and also outlines one element: a
    /// note's, or the one a pick returned while its note is written.
    pub async fn set_note_markers_outlined(
        self,
        tab: &Tab,
        note_ids: &[String],
        outline: Option<MarkerOutline>,
    ) -> Result<NoteMarkers> {
        match self
            .0
            .request(Op::SetNoteMarkers {
                tab: tab.0.clone(),
                note_ids: note_ids.to_vec(),
                outline,
            })
            .await?
        {
            Reply::NoteMarkers(markers) => Ok(markers),
            other => Err(unexpected(other)),
        }
    }

    /// Compatibility path for older daemons or a legacy-locked request.
    pub async fn acknowledge_note(self, note: &str) -> Result<Note> {
        let note = note.to_owned();
        self.note(Op::NoteAck { note }).await
    }

    /// Answers with a capture of the note's element at the tab's current
    /// revision; [`NoteAnswer::element_missing`](crate::NoteAnswer::element_missing)
    /// when it is gone.
    pub async fn answer_note(self, note: &str, text: &str) -> Result<Note> {
        let (note, text) = (note.to_owned(), text.to_owned());
        self.note(Op::NoteAnswer { note, text }).await
    }

    pub async fn resolve_note(self, note: &str) -> Result<Note> {
        let note = note.to_owned();
        self.note(Op::NoteResolve { note }).await
    }

    /// Opens the note again; it keeps its last answer.
    pub async fn reopen_note(self, note: &str) -> Result<Note> {
        let note = note.to_owned();
        self.note(Op::NoteReopen { note }).await
    }

    /// Sends an open note to the agents that have its tab now, as when none
    /// of them can read it ([`Note::unreached`]).
    pub async fn send_note_again(self, note: &str) -> Result<Note> {
        let note = note.to_owned();
        self.note(Op::NoteSendAgain { note }).await
    }

    /// Publish a reply only if the answered request is still current.
    pub async fn reply_note(self, note: &str, request_revision: u64, text: &str) -> Result<Note> {
        self.reply_note_on(note, request_revision, text, None).await
    }

    /// Like [`Notes::reply_note`], about the element of `pick`
    /// ([`Notes::pick_for_note`]) if there is one.
    pub async fn reply_note_on(
        self,
        note: &str,
        request_revision: u64,
        text: &str,
        pick: Option<u64>,
    ) -> Result<Note> {
        self.note(Op::NoteReply {
            note: note.into(),
            request_revision,
            text: text.into(),
            pick,
        })
        .await
    }

    /// Fetch an archived answer by its one-based round number.
    pub async fn note_round_image(self, note: &str, round: u64) -> Result<Screenshot> {
        self.capture(Op::NoteRoundImage {
            note: note.into(),
            round,
        })
        .await
    }

    pub async fn note_image(self, note: &str, image: NoteImage) -> Result<Screenshot> {
        self.capture(Op::NoteImage {
            note: note.into(),
            image,
        })
        .await
    }

    async fn capture(self, op: Op) -> Result<Screenshot> {
        match self.0.request(op).await? {
            Reply::Screenshot {
                png_base64,
                revision,
                element,
                note_capture,
            } => Screenshot::decode(png_base64, revision, element, note_capture),
            other => Err(unexpected(other)),
        }
    }

    async fn note(self, op: Op) -> Result<Note> {
        match self.0.request(op).await? {
            Reply::Note(note) => Ok(*note),
            other => Err(unexpected(other)),
        }
    }

    async fn notes(self, op: Op) -> Result<Vec<Note>> {
        match self.0.request(op).await? {
            Reply::Notes { notes } => Ok(notes),
            other => Err(unexpected(other)),
        }
    }
}

/// Keeps what the service refused as one note's result; any other error ends
/// the call.
fn refused_alone(result: Result<Note>) -> Result<Result<Note>> {
    match result {
        Err(e) if !matches!(e, Error::Service(_)) => Err(e),
        result => Ok(result),
    }
}
