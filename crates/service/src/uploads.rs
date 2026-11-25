//! Files staged for `upload` (#820): a client sends a file's contents in
//! chunks, each inside a message's 1 MiB, and commits them to a file input
//! with one call. The service holds them in memory and never opens a path
//! a client names.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use tokio::time::Instant;

use clast_browser_engine::UploadFile;
use clast_browser_protocol::{
    ErrorBody, ErrorCode, MAX_UPLOAD_BYTES, MAX_UPLOAD_CHUNK, MAX_UPLOAD_FILES, MAX_UPLOAD_STAGED,
};

/// How long an upload may stay staged before it is committed.
pub(crate) const STAGE_TIME: Duration = Duration::from_secs(5 * 60);

/// Most uploads one workspace may have staged at once, empty ones too.
const MAX_ENTRIES: usize = 2 * MAX_UPLOAD_FILES;

/// Longest file name, in bytes, as most file systems allow.
const MAX_NAME: usize = 255;

#[derive(Default)]
struct Inner {
    staged: HashMap<String, Staged>,
    /// Bytes of uploads no longer staged that an engine still holds: a
    /// commit's task can outlive its request, so they stay counted against
    /// [`MAX_UPLOAD_STAGED`] until it lets go. A weak reference keeps the
    /// allocation itself, so [`sweep`] reaps them every [`REAP_TIME`].
    held: Vec<(Weak<[u8]>, u64)>,
    /// A task is waiting to discard expired uploads; it ends when none
    /// are left, staged or held.
    sweeping: bool,
    /// Wakes the sweeper when bytes start being held.
    wake: Arc<tokio::sync::Notify>,
}

/// How often bytes an engine held are checked for being let go.
const REAP_TIME: Duration = Duration::from_secs(1);

impl Inner {
    /// Forgets the staged uploads `pick` names and those past their time,
    /// keeping track of the bytes someone else still holds.
    fn forget(&mut self, mut pick: impl FnMut(&str, &Staged) -> bool) {
        let held = &mut self.held;
        let before = held.len();
        self.staged.retain(|id, s| {
            let gone = pick(id, s) || s.started.elapsed() >= STAGE_TIME;
            if let (true, Some(whole)) = (gone, &s.whole)
                && Arc::strong_count(whole) > 1
            {
                held.push((Arc::downgrade(whole), s.size));
            }
            !gone
        });
        if held.len() > before {
            self.wake.notify_one();
        }
        held.retain(|(w, _)| w.strong_count() > 0);
    }

    /// Bytes staged or still held by an engine.
    fn bytes(&self) -> u64 {
        let staged: u64 = self.staged.values().map(|s| s.size).sum();
        let held: u64 = self.held.iter().map(|(_, size)| size).sum();
        staged + held
    }
}

struct Staged {
    /// The connection that started it: only it sends chunks and commits,
    /// and its uploads go when it closes.
    conn: u64,
    name: String,
    mime: String,
    size: u64,
    /// The bytes so far, until the last chunk moves them to `whole`.
    bytes: Vec<u8>,
    whole: Option<Arc<[u8]>>,
    started: Instant,
}

impl Staged {
    fn received(&self) -> u64 {
        self.whole.as_ref().map_or(self.bytes.len(), |w| w.len()) as u64
    }
}

/// One workspace's staged uploads.
#[derive(Default)]
pub(crate) struct Uploads(Arc<Mutex<Inner>>);

impl Uploads {
    /// Stages an empty upload for `conn` and returns its id. It is
    /// discarded after [`STAGE_TIME`] unless committed first, or when
    /// `conn` closes.
    pub(crate) fn start(
        &self,
        conn: u64,
        id: String,
        name: String,
        mime: String,
        size: u64,
    ) -> Result<String, ErrorBody> {
        if name.is_empty()
            || name.len() > MAX_NAME
            || name == "."
            || name == ".."
            || name.contains(['/', '\\', '\0'])
        {
            return Err(bad(format!(
                "a file name is 1 to {MAX_NAME} bytes with no path separators"
            )));
        }
        if mime.len() > MAX_NAME || mime.contains(['\r', '\n']) {
            return Err(bad(format!(
                "a file type is at most {MAX_NAME} bytes on one line"
            )));
        }
        if size > MAX_UPLOAD_BYTES {
            return Err(bad(format!("a file is at most {MAX_UPLOAD_BYTES} bytes")));
        }
        let mut inner = self.live();
        let held = inner.bytes();
        if held + size > MAX_UPLOAD_STAGED || inner.staged.len() >= MAX_ENTRIES {
            return Err(ErrorBody {
                code: ErrorCode::Busy,
                message: format!(
                    "the workspace has {} uploads and {held} bytes staged or still being set, of {MAX_ENTRIES} and {MAX_UPLOAD_STAGED}: commit or discard them, close the connection that staged them, or wait for them to expire or finish",
                    inner.staged.len()
                ),
            });
        }
        inner.staged.insert(
            id.clone(),
            Staged {
                conn,
                name,
                mime,
                size,
                bytes: Vec::new(),
                whole: (size == 0).then(|| Arc::from(Vec::new())),
                started: Instant::now(),
            },
        );
        if !std::mem::replace(&mut inner.sweeping, true) {
            tokio::spawn(sweep(Arc::downgrade(&self.0)));
        }
        Ok(id)
    }

    /// Appends `data` at `offset`, which must be the count received so far.
    /// Returns the new count.
    pub(crate) fn chunk(
        &self,
        conn: u64,
        id: &str,
        offset: u64,
        data: &[u8],
    ) -> Result<u64, ErrorBody> {
        if data.len() > MAX_UPLOAD_CHUNK {
            return Err(bad(format!("a chunk is at most {MAX_UPLOAD_CHUNK} bytes")));
        }
        let mut inner = self.live();
        let s = inner
            .staged
            .get_mut(id)
            .filter(|s| s.conn == conn)
            .ok_or_else(|| unknown(id))?;
        let received = s.received();
        if offset != received {
            return Err(bad(format!(
                "the upload has {received} bytes: send the chunk at offset {received}"
            )));
        }
        if received + data.len() as u64 > s.size {
            return Err(bad(format!("the upload was started with {} bytes", s.size)));
        }
        s.bytes.extend_from_slice(data);
        if s.bytes.len() as u64 == s.size {
            s.whole = Some(std::mem::take(&mut s.bytes).into());
        }
        Ok(s.received())
    }

    /// `conn`'s complete uploads `ids`, in order, still staged: they stay
    /// until [`Uploads::remove`], so a commit that fails keeps them.
    pub(crate) fn files(&self, conn: u64, ids: &[String]) -> Result<Vec<UploadFile>, ErrorBody> {
        if ids.is_empty() || ids.len() > MAX_UPLOAD_FILES {
            return Err(bad(format!("an upload sets 1 to {MAX_UPLOAD_FILES} files")));
        }
        let inner = self.live();
        let staged = &inner.staged;
        ids.iter()
            .enumerate()
            .map(|(i, id)| {
                let s = staged
                    .get(id)
                    .filter(|s| s.conn == conn)
                    .ok_or_else(|| unknown(id))?;
                if ids[..i].contains(id) {
                    return Err(bad(format!("upload {id} is named twice")));
                }
                let whole = s.whole.clone().ok_or_else(|| {
                    bad(format!(
                        "upload {id} has {} of {} bytes",
                        s.received(),
                        s.size
                    ))
                })?;
                Ok(UploadFile {
                    name: s.name.clone(),
                    mime: s.mime.clone(),
                    bytes: whole,
                })
            })
            .collect()
    }

    /// Forgets uploads a commit used.
    pub(crate) fn remove(&self, ids: &[String]) {
        self.live().forget(|id, _| ids.iter().any(|i| i == id));
    }

    /// Forgets `conn`'s uploads among `ids`; others' and unknown ids are
    /// left alone.
    pub(crate) fn discard(&self, conn: u64, ids: &[String]) {
        self.live()
            .forget(|id, s| s.conn == conn && ids.iter().any(|i| i == id));
    }

    /// Forgets the uploads a closed connection staged.
    pub(crate) fn closed(&self, conn: u64) {
        self.live().forget(|_, s| s.conn == conn);
    }

    /// The uploads, without those past their time.
    fn live(&self) -> std::sync::MutexGuard<'_, Inner> {
        let mut inner = lock(&self.0);
        inner.forget(|_, _| false);
        inner
    }
}

fn lock(inner: &Mutex<Inner>) -> std::sync::MutexGuard<'_, Inner> {
    inner.lock().unwrap_or_else(|e| e.into_inner())
}

/// Discards uploads as they expire and frees bytes an engine let go,
/// without waiting for another call, and ends once none are staged or held.
async fn sweep(inner: std::sync::Weak<Mutex<Inner>>) {
    loop {
        let (next, wake) = {
            let Some(inner) = inner.upgrade() else { return };
            let mut inner = lock(&inner);
            inner.forget(|_, _| false);
            let expires = inner.staged.values().map(|s| s.started + STAGE_TIME);
            let reap = (!inner.held.is_empty()).then(|| Instant::now() + REAP_TIME);
            match expires.chain(reap).min() {
                Some(next) => (next, inner.wake.clone()),
                None => {
                    inner.sweeping = false;
                    return;
                }
            }
        };
        tokio::select! {
            () = tokio::time::sleep_until(next) => {}
            () = wake.notified() => {}
        }
    }
}

fn bad(message: String) -> ErrorBody {
    ErrorBody {
        code: ErrorCode::BadRequest,
        message,
    }
}

fn unknown(id: &str) -> ErrorBody {
    ErrorBody {
        code: ErrorCode::UnknownUpload,
        message: format!("no staged upload {id}: start it again"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const C: u64 = 1;

    fn start(u: &Uploads, id: &str, size: u64) -> Result<String, ErrorBody> {
        u.start(C, id.into(), "a.txt".into(), "text/plain".into(), size)
    }

    fn ids(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|&i| i.to_owned()).collect()
    }

    #[tokio::test]
    async fn chunks_arrive_in_order_and_stay_until_removed() {
        let u = Uploads::default();
        start(&u, "u1", 5).unwrap();
        assert_eq!(u.chunk(C, "u1", 0, b"abc").unwrap(), 3);
        // A resend of the same chunk is refused with the count to resume at.
        let resend = u.chunk(C, "u1", 0, b"abc").unwrap_err();
        assert!(resend.message.contains("offset 3"), "{}", resend.message);
        let partial = u.files(C, &ids(&["u1"])).unwrap_err();
        assert_eq!(partial.code, ErrorCode::BadRequest);
        assert_eq!(u.chunk(C, "u1", 3, b"de").unwrap(), 5);
        let over = u.chunk(C, "u1", 5, b"f").unwrap_err();
        assert_eq!(over.code, ErrorCode::BadRequest);
        let files = u.files(C, &ids(&["u1"])).unwrap();
        assert_eq!(&*files[0].bytes, b"abcde");
        assert_eq!(files[0].mime, "text/plain");
        // A failed commit leaves it staged; a used one is gone.
        assert_eq!(u.files(C, &ids(&["u1"])).unwrap().len(), 1);
        u.remove(&ids(&["u1"]));
        let gone = u.files(C, &ids(&["u1"])).unwrap_err();
        assert_eq!(gone.code, ErrorCode::UnknownUpload);
    }

    #[tokio::test]
    async fn an_empty_file_is_complete_at_once() {
        let u = Uploads::default();
        start(&u, "u1", 0).unwrap();
        assert!(u.files(C, &ids(&["u1"])).unwrap()[0].bytes.is_empty());
    }

    #[tokio::test]
    async fn uploads_belong_to_the_connection_that_started_them() {
        let u = Uploads::default();
        start(&u, "u1", 1).unwrap();
        let other = u.chunk(2, "u1", 0, b"a").unwrap_err();
        assert_eq!(other.code, ErrorCode::UnknownUpload);
        u.chunk(C, "u1", 0, b"a").unwrap();
        let other = u.files(2, &ids(&["u1"])).unwrap_err();
        assert_eq!(other.code, ErrorCode::UnknownUpload);
        // Closing frees the space it held.
        start(&u, "u2", MAX_UPLOAD_BYTES).unwrap();
        u.closed(2);
        assert_eq!(u.files(C, &ids(&["u1"])).unwrap().len(), 1);
        u.closed(C);
        start(&u, "u3", MAX_UPLOAD_BYTES).unwrap();
        start(&u, "u4", MAX_UPLOAD_BYTES).unwrap();
    }

    #[tokio::test]
    async fn names_sizes_and_the_workspace_cap_are_checked() {
        let u = Uploads::default();
        for name in ["", ".", "..", "a/b", "a\\b", "a\0b", &"x".repeat(256)] {
            let e = u
                .start(C, "u".into(), name.into(), String::new(), 1)
                .unwrap_err();
            assert_eq!(e.code, ErrorCode::BadRequest, "{name:?}");
        }
        let big = start(&u, "big", MAX_UPLOAD_BYTES + 1).unwrap_err();
        assert_eq!(big.code, ErrorCode::BadRequest);
        start(&u, "u1", MAX_UPLOAD_BYTES).unwrap();
        start(&u, "u2", MAX_UPLOAD_BYTES).unwrap();
        assert_eq!(start(&u, "u3", 1).unwrap_err().code, ErrorCode::Busy);
        let chunk = vec![0; MAX_UPLOAD_CHUNK + 1];
        let e = u.chunk(C, "u1", 0, &chunk).unwrap_err();
        assert_eq!(e.code, ErrorCode::BadRequest);
        // Empty files count against the number staged.
        let u = Uploads::default();
        for i in 0..MAX_ENTRIES {
            start(&u, &format!("e{i}"), 0).unwrap();
        }
        assert_eq!(start(&u, "one-more", 0).unwrap_err().code, ErrorCode::Busy);
    }

    /// #855: an engine's upload task outlives a request its client drops,
    /// and the bytes it holds count until it ends.
    #[tokio::test]
    async fn bytes_an_engine_still_holds_count_against_the_cap() {
        let u = Uploads::default();
        for id in ["u1", "u2"] {
            start(&u, id, MAX_UPLOAD_BYTES).unwrap();
            let data = vec![0; MAX_UPLOAD_CHUNK];
            let mut sent = 0;
            while sent < MAX_UPLOAD_BYTES {
                let n = (MAX_UPLOAD_BYTES - sent).min(MAX_UPLOAD_CHUNK as u64) as usize;
                sent = u.chunk(C, id, sent, &data[..n]).unwrap();
            }
        }
        // The engine's copy of a commit, then the client goes away.
        let engine = u.files(C, &ids(&["u1"])).unwrap();
        u.closed(C);
        start(&u, "u3", MAX_UPLOAD_BYTES).unwrap();
        assert_eq!(start(&u, "u4", 1).unwrap_err().code, ErrorCode::Busy);
        drop(engine);
        start(&u, "u4", MAX_UPLOAD_BYTES).unwrap();
    }

    /// The weak reference that counts held bytes keeps their allocation,
    /// so it goes soon after the engine lets go, with no other call; a
    /// commit nobody else holds leaves none.
    #[tokio::test(start_paused = true)]
    async fn bytes_an_engine_let_go_are_freed_without_another_call() {
        let u = Uploads::default();
        start(&u, "u1", 1).unwrap();
        u.chunk(C, "u1", 0, b"a").unwrap();
        let engine = u.files(C, &ids(&["u1"])).unwrap();
        u.closed(C);
        assert_eq!(lock(&u.0).held.len(), 1);
        drop(engine);
        tokio::time::sleep(REAP_TIME * 2).await;
        let inner = lock(&u.0);
        assert!(inner.held.is_empty() && !inner.sweeping);
        drop(inner);

        start(&u, "u2", 1).unwrap();
        u.chunk(C, "u2", 0, b"a").unwrap();
        drop(u.files(C, &ids(&["u2"])).unwrap());
        u.remove(&ids(&["u2"]));
        assert!(lock(&u.0).held.is_empty());
    }

    #[tokio::test]
    async fn a_connection_discards_only_its_own_uploads() {
        let u = Uploads::default();
        start(&u, "u1", MAX_UPLOAD_BYTES).unwrap();
        start(&u, "u2", MAX_UPLOAD_BYTES).unwrap();
        u.discard(2, &ids(&["u1"]));
        assert_eq!(start(&u, "u3", 1).unwrap_err().code, ErrorCode::Busy);
        u.discard(C, &ids(&["u1", "nope"]));
        start(&u, "u3", 1).unwrap();
    }

    #[tokio::test]
    async fn a_commit_with_one_bad_upload_gets_none() {
        let u = Uploads::default();
        start(&u, "u1", 1).unwrap();
        u.chunk(C, "u1", 0, b"a").unwrap();
        let e = u.files(C, &ids(&["u1", "nope"])).unwrap_err();
        assert_eq!(e.code, ErrorCode::UnknownUpload);
        let e = u.files(C, &ids(&["u1", "u1"])).unwrap_err();
        assert_eq!(e.code, ErrorCode::BadRequest);
        assert_eq!(u.files(C, &ids(&["u1"])).unwrap().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn an_uncommitted_upload_is_discarded_after_five_minutes() {
        let u = Uploads::default();
        start(&u, "u1", 1).unwrap();
        tokio::time::sleep(STAGE_TIME / 2).await;
        start(&u, "u2", 1).unwrap();
        tokio::time::sleep(STAGE_TIME / 2 + Duration::from_secs(1)).await;
        // One sweeper freed each as it expired, without another call.
        assert_eq!(lock(&u.0).staged.keys().collect::<Vec<_>>(), ["u2"]);
        tokio::time::sleep(STAGE_TIME / 2).await;
        let inner = lock(&u.0);
        assert!(inner.staged.is_empty() && !inner.sweeping);
        drop(inner);
        let e = u.chunk(C, "u1", 0, b"a").unwrap_err();
        assert_eq!(e.code, ErrorCode::UnknownUpload);
    }
}
