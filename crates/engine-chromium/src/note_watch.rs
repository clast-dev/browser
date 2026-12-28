//! Tells when note markers have to be set again (#1058): a noted element left
//! the page, or the page changed while a note's element is not there.
//!
//! [`WATCH`] runs in the engine's isolated world of the page, and of each frame
//! that matters. It reports through [`BINDING`], which exists only in those
//! worlds, and only when something changed: nobody asks the page meanwhile.
//! The reader ([`crate::cdp`]) hears the reports, and which frames show another
//! document or are gone. One task per tab sends the event, and leaves the page
//! alone for [`APART`] after each new set of markers: on a page that never
//! rests, each one costs a snapshot.

use std::collections::{HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use clast_browser_engine::{EngineError, Result, TabEvent, TabEventKind, TabId};
use futures_util::future::join_all;
use serde_json::{Value, json};
use tokio::sync::{broadcast, watch};
use tokio::task::AbortHandle;
use tokio::time::Instant;

use crate::cdp::Cdp;
use crate::frames::{Element, MAX_FRAMES, READ_WITHIN};
use crate::{INPUT_WORLD, Shared, Tab};

/// Called by [`WATCH`] in the isolated world, with nothing to say but that
/// something changed.
pub(crate) const BINDING: &str = "clastNotes";
const WATCH: &str = include_str!("note_watch.js");
const GROUP: &str = "clast-note-watch";
const STOP: &str = "globalThis.__clastNotes?.stop()";

/// A page that changes something mostly changes more at once.
const SETTLE: Duration = Duration::from_millis(100);
const APART: Duration = Duration::from_secs(1);

static NEXT: AtomicU64 = AtomicU64::new(1);

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// What the reader hears about a page's notes.
#[derive(Default)]
pub(crate) struct Heard {
    frames: Mutex<Frames>,
    changed: watch::Sender<()>,
    /// When the markers were last set.
    set: Mutex<Option<Instant>>,
}

/// The frames whose documents matter to a note.
#[derive(Default)]
struct Frames {
    all: bool,
    noted: HashSet<String>,
}

impl Heard {
    pub(crate) fn report(&self) {
        self.changed.send_replace(());
    }

    /// The frame shows another document, has loaded it, or is gone.
    pub(crate) fn frame_changed(&self, frame: &str) {
        let frames = lock(&self.frames);
        if frames.all || frames.noted.contains(frame) {
            self.report();
        }
    }
}

/// The frame that a CDP event says has changed.
pub(crate) fn changed_frame<'a>(method: &str, params: &'a Value) -> Option<&'a str> {
    match method {
        "Page.frameNavigated" => params["frame"]["id"].as_str(),
        "Page.frameStoppedLoading" | "Page.frameDetached" => params["frameId"].as_str(),
        _ => None,
    }
}

/// An isolated world by its session and execution context.
type World = (String, i64);

/// A tab whose notes are watched. Dropped, it sends no more events.
pub(crate) struct Watching {
    teller: AbortHandle,
    /// Reaches the frames for the newest set of markers.
    frames: Option<AbortHandle>,
    /// Where [`WATCH`] runs.
    worlds: Arc<Mutex<HashSet<World>>>,
}

impl Drop for Watching {
    fn drop(&mut self) {
        self.teller.abort();
        if let Some(frames) = &self.frames {
            frames.abort();
        }
    }
}

/// One new set of markers.
pub(crate) struct Round {
    id: u64,
    /// Where its elements in frames are.
    worlds: HashSet<World>,
    /// Those frames, and the ones around them.
    frames: HashSet<String>,
    /// The sessions of frames that do not answer.
    stuck: HashSet<String>,
}

/// Has `world` follow `round`; `awaited` as in [`WATCH`].
async fn follow(cdp: &Cdp, (session, context): &World, round: u64, awaited: bool) -> bool {
    let bound = cdp.call_within(Some(session), "Runtime.addBinding", binding(), READ_WITHIN);
    if bound.await.is_err() {
        return false;
    }
    let params = watch(*context, round, awaited);
    let run = cdp.call_within(Some(session), "Runtime.callFunctionOn", params, READ_WITHIN);
    run.await.is_ok()
}

/// [`WATCH`] as a function.
fn script() -> &'static str {
    WATCH.trim_end().trim_end_matches(';')
}

/// Runs [`WATCH`] in `context` for the elements that are in the overlay there.
fn watch(context: i64, round: u64, awaited: bool) -> Value {
    json!({
        "executionContextId": context,
        "functionDeclaration": script(),
        "arguments": [{ "value": round }, { "value": awaited }],
        "returnByValue": true,
    })
}

fn binding() -> Value {
    json!({ "name": BINDING, "executionContextName": INPUT_WORLD })
}

fn stop(cdp: &Cdp, worlds: impl IntoIterator<Item = World>) {
    for (session, context) in worlds {
        let params = json!({ "expression": STOP, "contextId": context });
        cdp.send_and_forget(Some(&session), "Runtime.evaluate", params);
    }
}

/// The frames in the page's sessions, without its main one.
async fn frame_worlds(cdp: &Cdp, main: &str, sessions: Vec<String>) -> HashSet<World> {
    let trees = sessions.into_iter().map(|session| async {
        let tree = cdp
            .call_within(Some(&session), "Page.getFrameTree", json!({}), READ_WITHIN)
            .await
            .unwrap_or_default();
        let mut frames = Vec::new();
        // The outer ones first, as a snapshot reads them.
        let mut trees = VecDeque::from([&tree["frameTree"]]);
        while let Some(tree) = trees.pop_front() {
            frames.extend(tree["frame"]["id"].as_str().map(str::to_owned));
            trees.extend(tree["childFrames"].as_array().into_iter().flatten());
        }
        (session, frames)
    });
    let trees = join_all(trees).await;
    let frames = trees.iter().flat_map(|(session, frames)| {
        let inner = frames.iter().filter(|frame| *frame != main);
        inner.map(move |frame| (session, frame))
    });
    let worlds = frames.take(MAX_FRAMES).map(|(session, frame)| async move {
        let params = json!({ "frameId": frame, "worldName": INPUT_WORLD });
        let method = "Page.createIsolatedWorld";
        let world = cdp.call_within(Some(session), method, params, READ_WITHIN);
        let context = world.await.ok()?["executionContextId"].as_i64()?;
        Some((session.clone(), context))
    });
    join_all(worlds).await.into_iter().flatten().collect()
}

/// Sends the event for what is heard.
async fn tell(
    heard: Arc<Heard>,
    mut changed: watch::Receiver<()>,
    id: TabId,
    tab: Weak<Tab>,
    out: broadcast::Sender<TabEvent>,
) {
    let mut last: Option<Instant> = None;
    while changed.changed().await.is_ok() {
        let settled = Instant::now() + SETTLE;
        loop {
            let rested = last.max(*lock(&heard.set)).map(|at| at + APART);
            let due = rested.map_or(settled, |rested| rested.max(settled));
            if Instant::now() >= due {
                break;
            }
            tokio::time::sleep_until(due).await;
        }
        changed.borrow_and_update();
        last = Some(Instant::now());
        let Some(tab) = tab.upgrade() else { return };
        // As the tab's watcher does: nothing follows the tab's close.
        let open = tab.open.lock().unwrap_or_else(|e| e.into_inner());
        if *open && !tab.leaving.load(Ordering::Relaxed) {
            let _ = out.send(TabEvent {
                tab: id.clone(),
                kind: TabEventKind::NoteAnchorLost,
            });
        }
    }
}

impl Shared {
    /// Starts a new set of markers. What the page reports from now on is heard.
    pub(crate) fn note_round(&self, id: &TabId, tab: &Arc<Tab>) -> Round {
        let mut watching = lock(&tab.note_watch);
        let watching = watching.get_or_insert_with(|| {
            let heard = tab.revision.notes();
            let teller = tell(
                heard.clone(),
                heard.changed.subscribe(),
                id.clone(),
                Arc::downgrade(tab),
                self.events.clone(),
            );
            Watching {
                teller: tokio::spawn(teller).abort_handle(),
                frames: None,
                worlds: Arc::default(),
            }
        });
        if let Some(frames) = watching.frames.take() {
            frames.abort();
        }
        Round {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            worlds: HashSet::new(),
            frames: HashSet::new(),
            stuck: HashSet::new(),
        }
    }

    /// Adds the element of a note in a frame to `round`. False when it has
    /// left the frame's document. In a frame that does not answer it is still
    /// there, as far as anyone knows: the tab waits for each only once.
    pub(crate) async fn watch_framed_note(
        &self,
        tab: &Tab,
        r: &str,
        element: &Element,
        round: &mut Round,
    ) -> Result<bool> {
        let session = element.session(tab);
        if round.stuck.contains(session) {
            return Ok(true);
        }
        let followed = self.follow_framed_note(tab, r, element, round);
        match tokio::time::timeout(READ_WITHIN, followed).await {
            Ok(followed) => followed,
            Err(_) => {
                let group = json!({ "objectGroup": GROUP });
                let release = "Runtime.releaseObjectGroup";
                self.cdp.send_and_forget(Some(session), release, group);
                round.stuck.insert(session.to_owned());
                Ok(true)
            }
        }
    }

    async fn follow_framed_note(
        &self,
        tab: &Tab,
        r: &str,
        element: &Element,
        round: &mut Round,
    ) -> Result<bool> {
        let session = element.session(tab).to_owned();
        let around = element.outwards().into_iter();
        let frames: Vec<_> = around
            .filter_map(|e| e.frame.as_ref().map(|f| f.id().to_owned()))
            .collect();
        // Both before the element is followed, so that nothing about it is
        // missed, nor left behind should the round be cut short.
        lock(&tab.revision.notes().frames)
            .noted
            .extend(frames.iter().cloned());
        let world = (session, self.world_of(tab, element).await?);
        if let Some(watching) = lock(&tab.note_watch).as_ref() {
            lock(&watching.worlds).insert(world.clone());
        }
        let connected = async {
            self.frame_call(tab, Some(&world.0), "Runtime.addBinding", binding())
                .await?;
            let object = self.isolated_element(tab, r, element, GROUP).await?;
            let args = json!([
                { "value": round.id },
                { "value": null },
                { "objectId": object.id },
            ]);
            self.on_isolated(tab, &object, script(), args).await
        }
        .await;
        self.release(tab, element, GROUP).await;
        match connected {
            Ok(connected) if connected == "connected" => {
                round.worlds.insert(world);
                round.frames.extend(frames);
                Ok(true)
            }
            Ok(_) | Err(EngineError::StaleRef(_)) => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// Follows the elements of the note markers just drawn in `world`, and
    /// those of `round`. With `awaited`, a note has no element in the page:
    /// every change can bring it.
    pub(crate) async fn watch_notes(
        &self,
        tab: &Tab,
        world: i64,
        round: Round,
        awaited: bool,
    ) -> Result<()> {
        let heard = tab.revision.notes();
        *lock(&heard.frames) = Frames {
            all: awaited,
            noted: round.frames,
        };
        let main = (tab.session.clone(), world);
        let Some(worlds) = lock(&tab.note_watch).as_ref().map(|w| w.worlds.clone()) else {
            return Ok(());
        };
        lock(&worlds).insert(main.clone());
        self.call(tab, "Runtime.addBinding", binding()).await?;
        let params = watch(world, round.id, awaited);
        let ran = self.call(tab, "Runtime.callFunctionOn", params).await?;
        if !ran["result"]["value"].is_string() {
            return Err(EngineError::Engine("the notes are not watched".into()));
        }
        *lock(&heard.set) = Some(Instant::now());
        // Not waited for: a frame that does not answer holds up no marker. An
        // element that comes before its frame is reached is found all the
        // same, as WATCH reports once when it starts to await one.
        let cdp = self.cdp.clone();
        // The page's own frames first: only so many are followed.
        let mut sessions = vec![tab.session.clone()];
        sessions.extend(tab.revision.frame_sessions());
        let (target, noted) = (tab.target.clone(), round.worlds);
        let frames = tokio::spawn(async move {
            let mut reached = noted;
            if awaited {
                reached.extend(frame_worlds(&cdp, &target, sessions).await);
            }
            let old: Vec<World> = {
                let mut worlds = lock(&worlds);
                let old = worlds
                    .iter()
                    .filter(|w| **w != main && !reached.contains(*w));
                let old = old.cloned().collect();
                *worlds = reached.iter().cloned().chain([main]).collect();
                old
            };
            stop(&cdp, old);
            let follows = reached.iter().map(|w| follow(&cdp, w, round.id, awaited));
            join_all(follows).await;
        });
        if let Some(watching) = lock(&tab.note_watch).as_mut() {
            watching.frames = Some(frames.abort_handle());
        }
        Ok(())
    }

    /// No note of the tab has a marker any more.
    pub(crate) fn forget_notes(&self, tab: &Tab) {
        *lock(&tab.revision.notes().frames) = Frames::default();
        if let Some(watching) = lock(&tab.note_watch).take() {
            stop(&self.cdp, lock(&watching.worlds).drain());
        }
    }
}
