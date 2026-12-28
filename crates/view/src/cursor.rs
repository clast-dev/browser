//! The agent cursor over a hosted tab (#818): a click-through view the app
//! puts above its page view. It shows the agents' pointer and ref actions,
//! drawn by `clast-browser-cursor`. The overlay lives outside the page,
//! so screenshots of web content never contain it.
//!
//! [`AgentCursor`] is the cursor's state, fed from the host's calls on any
//! thread. [`Overlay`] draws it on AppKit's thread while it is visible.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::mem::ManuallyDrop;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, Weak, mpsc};
use std::time::{Duration, Instant};

use block2::RcBlock;
use clast_browser_cursor::{
    Backdrop, Cursor, IDLE_FRAME, Pose, Renderer, Scene, SettingsFile, SurfaceTargetUnsafe,
    backdrop_side,
};
use clast_browser_engine::TabId;
use clast_browser_sdk::Tab;
use dispatch2::{DispatchQueue, DispatchTime};
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{AnyObject, NSObjectProtocol};
use objc2::{Encoding, MainThreadMarker, MainThreadOnly, RefEncode, class, define_class, msg_send};
use objc2_app_kit::{NSImage, NSView, NSWindowOcclusionState};
use objc2_foundation::{NSError, NSPoint, NSRect, NSSize};
use objc2_web_kit::{WKSnapshotConfiguration, WKWebView};

use crate::hosted::HostedViews;

/// One pointer event the host dispatched, at viewport points in CSS pixels.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Pointer {
    /// The pointer is about to act at a point in the element with this box.
    Aim([f64; 2], [f64; 4]),
    Move([f64; 2]),
    Press([f64; 2]),
    Drag([f64; 2]),
    Release([f64; 2]),
    /// The button was released where the pointer is.
    Lift,
}

/// Where the agent cursor is shown.
#[derive(Debug, Clone, PartialEq)]
pub struct AgentCursorState {
    pub tab: Tab,
    /// The viewport point the pointer last went to, in CSS pixels.
    pub at: [f64; 2],
    /// Whether the left button is down.
    pub pressed: bool,
}

#[derive(Default)]
struct State {
    /// How often each service tab's cursor was cleared. An event marked
    /// before a clear is dropped, so a call that was in flight never shows
    /// a cursor again. Tab ids never repeat, so entries stay.
    cleared: HashMap<String, u64>,
    /// Bumped whenever the cursor is cleared or changes tab.
    epoch: u64,
    /// The service tab the cursor is in, and its native page.
    owner: Option<(String, TabId)>,
    /// The grant of the agent that last moved the cursor, if it has one.
    grant: Option<String>,
    /// Grants that ended: a call of theirs still in flight never shows the
    /// cursor again. Grant ids never repeat, so entries stay.
    ended: HashSet<String>,
    /// The page the cursor is drawn over; kept while a cleared cursor
    /// fades out.
    page: Option<TabId>,
    ref_action: bool,
    cursor: Cursor,
    /// The cursor's settings file, and when it was last looked at.
    settings: SettingsFile,
    settings_read: Option<f64>,
}

/// What a pointer call takes along from before it runs: how often its tab's
/// cursor was cleared by then, and the grant it runs for.
#[derive(Clone, Copy)]
pub(crate) struct Mark<'a> {
    cleared: u64,
    grant: Option<&'a str>,
}

impl Mark<'_> {
    pub(crate) fn of(self, grant: Option<&str>) -> Mark<'_> {
        Mark { grant, ..self }
    }
}

/// The agents' pointer in one host's tabs. One tab shows it at a time: the
/// one that last got pointer input.
pub(crate) struct AgentCursor {
    id: u64,
    started: Instant,
    state: Mutex<State>,
}

impl AgentCursor {
    pub(crate) fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            started: Instant::now(),
            state: Mutex::default(),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn now(&self) -> f64 {
        self.started.elapsed().as_secs_f64()
    }

    /// Taken before a pointer call runs, for [`Self::show`].
    pub(crate) fn mark(&self, tab: &str) -> Mark<'static> {
        Mark {
            cleared: self.state().cleared.get(tab).copied().unwrap_or(0),
            grant: None,
        }
    }

    pub(crate) fn show(&self, mark: Mark, tab: &str, page: &TabId, pointer: Pointer) {
        self.show_input(mark, tab, page, pointer, false);
    }

    /// Show a ref action. For an aim, returns how long to let it reach the target.
    pub(crate) fn show_ref(
        &self,
        mark: Mark,
        tab: &str,
        page: &TabId,
        pointer: Pointer,
    ) -> Duration {
        self.show_input(mark, tab, page, pointer, true)
    }

    /// Show `pointer` in `tab`, unless its cursor was cleared since `mark` or
    /// the grant it runs for ended.
    fn show_input(
        &self,
        mark: Mark,
        tab: &str,
        page: &TabId,
        pointer: Pointer,
        ref_action: bool,
    ) -> Duration {
        let now = self.now();
        let delay = {
            let mut state = self.state();
            if state.cleared.get(tab).copied().unwrap_or(0) != mark.cleared
                || mark.grant.is_some_and(|grant| state.ended.contains(grant))
            {
                return Duration::ZERO;
            }
            // An edit made while the cursor was hidden times this event.
            state.refresh(now);
            let owned = state
                .owner
                .as_ref()
                .is_some_and(|(owner, shown)| owner == tab && shown == page);
            // A release never shows a hidden cursor, and the service sends one
            // for an agent that left, so it says nothing of whose it is.
            let release = matches!(pointer, Pointer::Release(_) | Pointer::Lift);
            if !owned {
                if release {
                    return Duration::ZERO;
                }
                state.cursor.clear();
                state.epoch += 1;
                state.owner = Some((tab.to_owned(), page.clone()));
                state.page = Some(page.clone());
            }
            if !release {
                state.grant = mark.grant.map(str::to_owned);
            }
            state.ref_action = ref_action;
            let point = |[x, y]: [f64; 2]| [x as f32, y as f32];
            let cursor = &mut state.cursor;
            let mut delay = Duration::ZERO;
            match pointer {
                Pointer::Aim(at, rect) => {
                    delay =
                        Duration::from_secs_f64(cursor.aim(point(at), rect.map(|v| v as f32), now));
                }
                Pointer::Move(at) => cursor.move_to(point(at), now),
                Pointer::Press(at) => cursor.press(point(at), now),
                Pointer::Drag(at) => cursor.drag(point(at), now),
                Pointer::Release(at) => cursor.release(point(at), now),
                Pointer::Lift => {
                    if let Some(at) = cursor.target() {
                        cursor.release(at, now);
                    }
                }
            }
            delay
        };
        self.wake();
        delay
    }

    /// Turning ref cues off leaves an existing pointer cursor alone.
    pub(crate) fn hide_ref(&self, tab: &str) {
        let mut state = self.state();
        if state.ref_action && state.owner.as_ref().is_some_and(|(owner, _)| owner == tab) {
            state.hide(self.now());
            drop(state);
            self.wake();
        }
    }

    /// Hides `tab`'s cursor: its page navigated, went away or left its
    /// window, or a person took the tab.
    pub(crate) fn clear(&self, tab: &str) {
        {
            let mut state = self.state();
            *state.cleared.entry(tab.to_owned()).or_default() += 1;
            if state.owner.as_ref().is_none_or(|(owner, _)| owner != tab) {
                return;
            }
            state.hide(self.now());
        }
        self.wake();
    }

    /// Hides the cursor in whichever tab `grant`'s agent moved it last, and
    /// for good: the grant ended.
    pub(crate) fn end_grant(&self, grant: &str) {
        {
            let mut state = self.state();
            state.ended.insert(grant.to_owned());
            if state.owner.is_none() || state.grant.as_deref() != Some(grant) {
                return;
            }
            state.hide(self.now());
        }
        self.wake();
    }

    /// Reads the cursor's settings from `path` from now on.
    fn watch_settings(&self, path: Option<PathBuf>) {
        let mut state = self.state();
        (state.settings, state.settings_read) = (SettingsFile::new(path), None);
    }

    pub(crate) fn shown(&self) -> Option<AgentCursorState> {
        let state = self.state();
        let (tab, _) = state.owner.as_ref()?;
        let [x, y] = state.cursor.target()?;
        Some(AgentCursorState {
            tab: Tab(tab.clone()),
            at: [f64::from(x), f64::from(y)],
            pressed: state.cursor.held(),
        })
    }

    /// Has the overlay, if the app made one, draw the change.
    fn wake(&self) {
        let id = self.id;
        DispatchQueue::main().exec_async(move || {
            if let Some(overlay) = overlay(id) {
                overlay.wake();
            }
        });
    }
}

impl State {
    /// Reads the settings file if it may have changed, at most every
    /// [`POLL`], and times later events with it. Returns whether the
    /// settings changed.
    fn refresh(&mut self, now: f64) -> bool {
        if self.settings_read.is_some_and(|read| now - read < POLL) {
            return false;
        }
        self.settings_read = Some(now);
        let changed = self.settings.poll();
        self.cursor.tune(&self.settings.settings().motion);
        changed
    }

    /// The cursor fades out over its page; for events it is gone at once.
    /// The backdrop is dropped all the same and no page snapshot is taken
    /// while it fades: the fade is drawn from the glass's lighting alone.
    /// Snapshots after a clear made the next hosted drag lose its press
    /// (`embedded_view`'s `sdk_pointer_reaches_the_hosted_view`).
    fn hide(&mut self, now: f64) {
        self.owner = None;
        self.cursor.hide(now);
        self.epoch += 1;
    }
}

impl Drop for AgentCursor {
    fn drop(&mut self) {
        let id = self.id;
        DispatchQueue::main().exec_async(move || {
            OVERLAYS.with(|overlays| overlays.borrow_mut().remove(&id));
        });
    }
}

thread_local! {
    /// The overlays of this process's hosts, by their cursor's id. Never
    /// dropped with the thread: a renderer that outlives its host would
    /// reach for wgpu's own thread-local state after that is gone.
    static OVERLAYS: ManuallyDrop<RefCell<HashMap<u64, Rc<Overlay>>>> =
        ManuallyDrop::new(RefCell::default());
}

fn overlay(id: u64) -> Option<Rc<Overlay>> {
    OVERLAYS.with(|overlays| overlays.borrow().get(&id).cloned())
}

/// The settings the host's overlay draws with: its file as last read,
/// which happens while the cursor shows.
pub(crate) fn drawn_settings(views: &HostedViews) -> Option<clast_browser_cursor::Settings> {
    overlay(views.cursor.id)?;
    Some(*views.cursor.state().settings.settings())
}

define_class!(
    // SAFETY: NSView permits subclassing and all access is on AppKit's thread.
    #[unsafe(super(NSView))]
    #[name = "ClastAgentCursorOverlay"]
    #[thread_kind = MainThreadOnly]
    struct OverlayView;

    unsafe impl NSObjectProtocol for OverlayView {}

    impl OverlayView {
        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool {
            true
        }

        // Clicks, scrolls and hovers go to the page below.
        #[unsafe(method_id(hitTest:))]
        fn hit_test(&self, _: NSPoint) -> Option<Retained<NSView>> {
            None
        }
    }
);

/// At most this many frames a second while the cursor moves.
const FRAME: f64 = 1.0 / 60.0;
/// While the cursor is shown but nothing moves, the settings file and the
/// page under it are still looked at this often.
const POLL: f64 = 0.5;
/// The backdrop is a square of at least this many points around the cursor,
/// taken at most every [`BACKDROP_EVERY`] seconds while the cursor moves. A
/// larger cursor or ring gets what it bends and [`BACKDROP_SLACK`] points
/// around that.
const BACKDROP_SIDE: f64 = 96.0;
const BACKDROP_SLACK: f64 = 24.0;
const BACKDROP_EVERY: f64 = 1.0 / 15.0;
/// The cursor's tip and centroid in its 26-unit box.
const TIP: [f64; 2] = [2.6625, 2.8625];
const CENTROID: [f64; 2] = [11.418, 11.45];

enum Stage {
    Cold,
    /// The renderer is being made on another thread.
    Warming(mpsc::Receiver<Result<Renderer, String>>),
    Ready(Box<Renderer>),
    Failed,
}

/// A backdrop snapshot: its viewport rect in CSS pixels and its pixels.
struct Snapshot {
    rect: [f64; 4],
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

/// The backdrop snapshots asked of WebKit. Only the last one counts: one
/// that was given up on answers into nothing.
#[derive(Default)]
struct Requests {
    last: Cell<u64>,
    /// Whether the last one is still out.
    waiting: Cell<bool>,
}

impl Requests {
    fn start(&self) -> u64 {
        self.last.set(self.last.get() + 1);
        self.waiting.set(true);
        self.last.get()
    }

    /// `request` answered. Returns whether it is the one waited for.
    fn finish(&self, request: u64) -> bool {
        let last = self.last.get() == request;
        if last {
            self.waiting.set(false);
        }
        last
    }
}

/// The cursor's view and what draws into it. AppKit's thread only.
pub(crate) struct Overlay {
    id: u64,
    views: Weak<HostedViews>,
    // Dropped before the layer it presents to.
    stage: RefCell<Stage>,
    view: Retained<OverlayView>,
    layer: Retained<AnyObject>,
    /// The scheduled tick: a later schedule supersedes it.
    tick: Cell<u64>,
    drawn_at: Cell<f64>,
    /// Something changed that the timeline does not know about.
    dirty: Cell<bool>,
    /// What the last frame showed, to notice a move or resize.
    drawn: Cell<u64>,
    /// Whether the timeline moved or breathed at the last frame.
    animating: Cell<bool>,
    /// The cursor's epoch the backdrop belongs to.
    epoch: Cell<u64>,
    snapshots: Requests,
    snapshot_at: Cell<f64>,
    snapshot: RefCell<Option<Snapshot>>,
    /// The renderer's backdrop: its pixels and their viewport rect, hashed,
    /// and that rect, to place them again when the page moves in this view.
    backdrop: Cell<u64>,
    backdrop_at: Cell<Option<[f64; 4]>>,
}

impl Overlay {
    /// The host's overlay, made on first use. `settings` is its settings
    /// file.
    pub(crate) fn view(
        mtm: MainThreadMarker,
        views: &std::sync::Arc<HostedViews>,
        settings: Option<PathBuf>,
    ) -> Retained<NSView> {
        let id = views.cursor.id;
        let overlay = overlay(id).unwrap_or_else(|| {
            let view = OverlayView::alloc(mtm).set_ivars(());
            // SAFETY: this NSView was allocated on the main thread.
            let view: Retained<OverlayView> =
                unsafe { msg_send![super(view), initWithFrame: NSRect::ZERO] };
            // SAFETY: a new CAMetalLayer, which the view hosts from here on.
            let layer: Retained<AnyObject> = unsafe {
                let layer: Retained<AnyObject> = msg_send![class!(CAMetalLayer), new];
                let _: () = msg_send![&*view, setLayer: &*layer];
                layer
            };
            view.setWantsLayer(true);
            view.setHidden(true);
            views.cursor.watch_settings(settings);
            let overlay = Rc::new(Overlay {
                id,
                views: std::sync::Arc::downgrade(views),
                stage: RefCell::new(Stage::Cold),
                view,
                layer,
                tick: Cell::new(0),
                drawn_at: Cell::new(f64::MIN),
                dirty: Cell::new(false),
                drawn: Cell::new(0),
                animating: Cell::new(false),
                epoch: Cell::new(0),
                snapshots: Requests::default(),
                snapshot_at: Cell::new(f64::MIN),
                snapshot: RefCell::new(None),
                backdrop: Cell::new(0),
                backdrop_at: Cell::new(None),
            });
            OVERLAYS.with(|overlays| overlays.borrow_mut().insert(id, overlay.clone()));
            // The pointer may have moved before the app asked for the view.
            overlay.wake();
            overlay
        });
        Retained::into_super(overlay.view.clone())
    }

    /// Draws soon: something changed.
    fn wake(self: &Rc<Self>) {
        self.dirty.set(true);
        let Some(views) = self.views.upgrade() else {
            return;
        };
        self.schedule((self.drawn_at.get() + FRAME - views.cursor.now()).max(0.0));
    }

    fn schedule(self: &Rc<Self>, delay: f64) {
        let tick = self.tick.get() + 1;
        self.tick.set(tick);
        let id = self.id;
        let when =
            DispatchTime::try_from(Duration::from_secs_f64(delay)).unwrap_or(DispatchTime::NOW);
        let run = move || {
            if let Some(overlay) = overlay(id).filter(|overlay| overlay.tick.get() == tick) {
                autoreleasepool(|_| overlay.frame());
            }
        };
        // The main queue takes work for as long as the process runs.
        let _ = DispatchQueue::main().after(when, run);
    }

    /// The renderer, once its thread has made it.
    fn warm(self: &Rc<Self>) {
        let mut stage = self.stage.borrow_mut();
        if matches!(*stage, Stage::Cold) {
            let (made, renderer) = mpsc::channel();
            let id = self.id;
            std::thread::spawn(move || {
                let _ = made.send(Renderer::new());
                DispatchQueue::main().exec_async(move || {
                    if let Some(overlay) = overlay(id) {
                        overlay.wake();
                    }
                });
            });
            *stage = Stage::Warming(renderer);
        }
        let Stage::Warming(renderer) = &*stage else {
            return;
        };
        let renderer = match renderer.try_recv() {
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => Err("its thread ended".to_owned()),
            Ok(renderer) => renderer.and_then(|mut renderer| {
                let layer = Retained::as_ptr(&self.layer).cast::<c_void>().cast_mut();
                // SAFETY: a live CAMetalLayer, which this overlay keeps for
                // longer than the renderer.
                unsafe { renderer.attach(SurfaceTargetUnsafe::CoreAnimationLayer(layer)) }?;
                Ok(renderer)
            }),
        };
        *stage = match renderer {
            Ok(renderer) => Stage::Ready(Box::new(renderer)),
            Err(error) => {
                eprintln!("clast-browser: the agent cursor cannot be drawn: {error}");
                Stage::Failed
            }
        };
    }

    /// Draws the cursor if it changed and schedules the next look.
    fn frame(self: &Rc<Self>) {
        let Some(views) = self.views.upgrade() else {
            return;
        };
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        let cursor = &views.cursor;
        let now = cursor.now();
        let still = reduce_motion();
        let (settings, pose, wait, page, epoch, target) = {
            let mut state = cursor.state();
            if state.refresh(now) {
                self.dirty.set(true);
            }
            let settings = *state.settings.settings();
            (
                settings,
                state.cursor.pose(now, &settings, still),
                state.cursor.next_frame(now, &settings, still),
                state.page.clone(),
                state.epoch,
                state.cursor.target(),
            )
        };
        if self.epoch.replace(epoch) != epoch {
            // Another page, or the same one after a clear: its pixels are new.
            *self.snapshot.borrow_mut() = None;
            self.backdrop.set(0);
            self.backdrop_at.set(None);
            if let Stage::Ready(renderer) = &mut *self.stage.borrow_mut() {
                renderer.set_backdrop(None);
            }
        }
        let Some((pose, page)) = pose.zip(page) else {
            // Hidden: give the surface's memory back.
            self.view.setHidden(true);
            if let Stage::Ready(renderer) = &mut *self.stage.borrow_mut() {
                renderer.resize(1, 1);
            }
            return;
        };
        self.warm();
        let web = views.context.view(mtm, &page).ok();
        let window = self.view.window();
        let here = web.zip(window).filter(|(web, window)| {
            web.window().as_deref() == Some(&**window) && !web.isHiddenOrHasHiddenAncestor()
        });
        if here.is_none() {
            // The page is in no window, in another one, or hidden while the
            // app shows something in its place: its cursor does not stay
            // behind here. Drawn again when the page is back.
            self.view.setHidden(true);
            self.dirty.set(true);
        }
        let shown = here.filter(|(_, window)| {
            window
                .occlusionState()
                .contains(NSWindowOcclusionState::Visible)
        });
        let mut stage = self.stage.borrow_mut();
        let (Some((web, window)), Stage::Ready(renderer)) = (shown, &mut *stage) else {
            // Not on screen, or not ready: look again later. The renderer's
            // thread wakes the overlay itself.
            if !matches!(*stage, Stage::Failed) {
                drop(stage);
                self.schedule(POLL);
            }
            return;
        };

        let scale = window.backingScaleFactor();
        let bounds = self.view.bounds();
        let pixels = |length: f64| (length * scale).round() as u32;
        renderer.resize(pixels(bounds.size.width), pixels(bounds.size.height));
        // Viewport CSS pixels to this view's pixels.
        let place = |[x, y, width, height]: [f64; 4]| {
            let rect = self
                .view
                .convertRect_fromView(viewport(&web, [x, y, width, height]), Some(&web));
            [
                rect.origin.x,
                rect.origin.y,
                rect.size.width,
                rect.size.height,
            ]
            .map(|v| (v * scale) as f32)
        };
        let point = |[x, y]: [f32; 2]| {
            let [x, y, ..] = place([f64::from(x), f64::from(y), 0.0, 0.0]);
            [x, y]
        };
        let web_bounds = web.bounds();
        let scene = Scene {
            time: now,
            pose: Pose {
                at: point(pose.at),
                outline: pose
                    .outline
                    .map(|(rect, opacity)| (place(rect.map(f64::from)), opacity)),
                ..pose
            },
            scale: scale as f32,
            clip: place([0.0, 0.0, web_bounds.size.width, web_bounds.size.height]),
        };

        if let Some(snapshot) = self.snapshot.borrow_mut().take() {
            let mut hasher = DefaultHasher::new();
            (snapshot.rect.map(f64::to_bits), &snapshot.rgba).hash(&mut hasher);
            if self.backdrop.replace(hasher.finish()) != hasher.finish() {
                self.backdrop_at.set(Some(snapshot.rect));
                renderer.set_backdrop(Some(Backdrop {
                    rect: place(snapshot.rect),
                    width: snapshot.width,
                    height: snapshot.height,
                    rgba: snapshot.rgba,
                }));
                self.dirty.set(true);
            }
        }
        // The same pixels are elsewhere in this view once the page has moved
        // under the overlay, as when an inspector docks beside it.
        if let Some(rect) = self.backdrop_at.get()
            && renderer.move_backdrop(place(rect))
        {
            self.dirty.set(true);
        }
        let moving = wait <= 0.0;
        // Where the glide ends: the pixels are there when the cursor
        // arrives, instead of trailing it on the way.
        let rest = target.unwrap_or(pose.at);
        let size = f64::from(settings.visibility.size_px) / 26.0;
        let centre = [0, 1].map(|i| f64::from(rest[i]) + (CENTROID[i] - TIP[i]) * size);
        let every = if moving { BACKDROP_EVERY } else { POLL };
        // One at a time; a snapshot WebKit never answered is given up on.
        // None for a cursor fading out: it is drawn from its lighting alone.
        let asked = now - self.snapshot_at.get();
        if target.is_some()
            && asked >= every
            && (!self.snapshots.waiting.get() || asked > 2.0 * POLL)
        {
            self.snapshot_at.set(now);
            // What these settings' glass and ring bend, and some way to move.
            let side =
                BACKDROP_SIDE.max(f64::from(backdrop_side(&settings)) + 2.0 * BACKDROP_SLACK);
            self.take_snapshot(&web, centre, side, epoch);
        }

        // A frame while the timeline moves, or when something else changed:
        // the cursor's place in this view, the settings, the backdrop.
        let mut hasher = DefaultHasher::new();
        (
            scene.pose.at.map(f32::to_bits),
            scene.clip.map(f32::to_bits),
            pixels(bounds.size.width),
            pixels(bounds.size.height),
        )
            .hash(&mut hasher);
        let moved = self.drawn.replace(hasher.finish()) != hasher.finish();
        let dirty = self.dirty.take();
        // One more frame after the timeline's last: a fade or ring that
        // ended since is drawn at its end, also when nothing breathes after.
        let animating = wait <= IDLE_FRAME;
        let ended = self.animating.replace(animating) && !animating;
        let mut settling = false;
        if animating || ended || moved || dirty {
            self.view.setHidden(false);
            settling = renderer.present(&scene, &settings);
            // A picture still settling on its backdrop is drawn again,
            // whatever the timeline says.
            self.dirty.set(settling);
            self.drawn_at.set(now);
        }
        drop(stage);
        let delay = if moving || settling {
            FRAME
        } else {
            wait.min(POLL)
        };
        self.schedule(delay.max(FRAME));
    }

    /// Asks WebKit for the page's pixels in a square of `side` points around
    /// `centre`, a viewport point.
    fn take_snapshot(self: &Rc<Self>, web: &WKWebView, centre: [f64; 2], side: f64, epoch: u64) {
        let bounds = web.bounds().size;
        let low = [0, 1].map(|i| (centre[i] - side / 2.0).floor().max(0.0));
        let high = [
            (centre[0] + side / 2.0).ceil().min(bounds.width),
            (centre[1] + side / 2.0).ceil().min(bounds.height),
        ];
        if high[0] - low[0] < 1.0 || high[1] - low[1] < 1.0 {
            return;
        }
        let rect = [low[0], low[1], high[0] - low[0], high[1] - low[1]];
        let request = self.snapshots.start();
        let overlay = Rc::downgrade(self);
        let done = RcBlock::new(move |image: *mut NSImage, _: *mut NSError| {
            let Some(overlay) = overlay.upgrade() else {
                return;
            };
            if !overlay.snapshots.finish(request) {
                return;
            }
            // SAFETY: WebKit lends the image for the duration of this block.
            let pixels = unsafe { image.as_ref() }.and_then(rgba);
            if let Some((width, height, rgba)) = pixels
                && overlay.epoch.get() == epoch
            {
                *overlay.snapshot.borrow_mut() = Some(Snapshot {
                    rect,
                    width,
                    height,
                    rgba,
                });
                // Drawn by the next frame; a still cursor waits for it.
                let now = overlay
                    .views
                    .upgrade()
                    .map_or(0.0, |views| views.cursor.now());
                overlay.schedule((overlay.drawn_at.get() + FRAME - now).max(0.0));
            }
        });
        // SAFETY: main-thread objects, a rect within the view's bounds, and
        // a block WebKit copies for asynchronous delivery. The snapshot
        // renders web content only, so it never contains this overlay.
        unsafe {
            let configuration = WKSnapshotConfiguration::new(web.mtm());
            configuration.setRect(viewport(web, rect));
            // The page as it is: waiting for its next paint costs a frame.
            configuration.setAfterScreenUpdates(false);
            web.takeSnapshotWithConfiguration_completionHandler(Some(&configuration), &done);
        }
    }
}

impl Drop for Overlay {
    fn drop(&mut self) {
        self.view.removeFromSuperview();
    }
}

/// A viewport rect in CSS pixels as a rect in the web view's own
/// coordinates. CSS pixels are view points at unit page zoom.
fn viewport(web: &WKWebView, [x, y, width, height]: [f64; 4]) -> NSRect {
    let y = if web.isFlipped() {
        y
    } else {
        web.bounds().size.height - y - height
    };
    NSRect::new(NSPoint::new(x, y), NSSize::new(width, height))
}

/// Whether the person asked the system to reduce motion.
fn reduce_motion() -> bool {
    // SAFETY: a plain accessor on the shared workspace, on AppKit's thread.
    unsafe {
        let workspace: Retained<AnyObject> = msg_send![class!(NSWorkspace), sharedWorkspace];
        msg_send![&*workspace, accessibilityDisplayShouldReduceMotion]
    }
}

/// An opaque Core Graphics image.
#[repr(C)]
struct CGImage {
    _private: [u8; 0],
}

// SAFETY: `CGImageRef`, as AppKit declares `CGImageForProposedRect:`.
unsafe impl RefEncode for CGImage {
    const ENCODING_REF: Encoding = Encoding::Pointer(&Encoding::Struct("CGImage", &[]));
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    static kCGColorSpaceSRGB: *const c_void;
    fn CGImageGetWidth(image: *const CGImage) -> usize;
    fn CGImageGetHeight(image: *const CGImage) -> usize;
    fn CGColorSpaceCreateWithName(name: *const c_void) -> *mut c_void;
    fn CGColorSpaceRelease(space: *mut c_void);
    fn CGBitmapContextCreate(
        data: *mut c_void,
        width: usize,
        height: usize,
        bits_per_component: usize,
        bytes_per_row: usize,
        space: *mut c_void,
        bitmap_info: u32,
    ) -> *mut c_void;
    fn CGContextDrawImage(context: *mut c_void, rect: NSRect, image: *const CGImage);
    fn CGContextRelease(context: *mut c_void);
}

/// The image's sRGB pixels, rows from the top, with its size.
fn rgba(image: &NSImage) -> Option<(u32, u32, Vec<u8>)> {
    /// `kCGImageAlphaPremultipliedLast`: RGBA, as the page is opaque.
    const RGBA: u32 = 1;
    // SAFETY: the image's own bitmap, drawn into a buffer of exactly the
    // size the context is told, which outlives the context.
    unsafe {
        let bitmap: *const CGImage = msg_send![
            image,
            CGImageForProposedRect: std::ptr::null_mut::<NSRect>(),
            context: std::ptr::null::<AnyObject>(),
            hints: std::ptr::null::<AnyObject>(),
        ];
        if bitmap.is_null() {
            return None;
        }
        let (width, height) = (CGImageGetWidth(bitmap), CGImageGetHeight(bitmap));
        if width == 0 || height == 0 || width.max(height) > 1024 {
            return None;
        }
        let mut pixels = vec![0u8; width * height * 4];
        let space = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
        let context = CGBitmapContextCreate(
            pixels.as_mut_ptr().cast(),
            width,
            height,
            8,
            width * 4,
            space,
            RGBA,
        );
        CGColorSpaceRelease(space);
        if context.is_null() {
            return None;
        }
        let whole = NSRect::new(NSPoint::ZERO, NSSize::new(width as f64, height as f64));
        CGContextDrawImage(context, whole, bitmap);
        CGContextRelease(context);
        Some((width as u32, height as u32, pixels))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shown(tab: &str, at: [f64; 2], pressed: bool) -> Option<AgentCursorState> {
        Some(AgentCursorState {
            tab: Tab(tab.into()),
            at,
            pressed,
        })
    }

    #[test]
    fn a_snapshot_given_up_on_answers_into_nothing() {
        let snapshots = Requests::default();
        assert!(!snapshots.waiting.get());
        let slow = snapshots.start();
        assert!(snapshots.waiting.get());
        // WebKit took too long: another one is asked for.
        let next = snapshots.start();
        // The first answers after all. Its pixels are older than the page,
        // and the second is still out.
        assert!(!snapshots.finish(slow));
        assert!(snapshots.waiting.get(), "one at a time, still");
        assert!(snapshots.finish(next));
        assert!(!snapshots.waiting.get());
    }

    #[test]
    fn a_call_in_flight_never_shows_a_cleared_cursor() {
        let cursor = AgentCursor::new();
        let page = TabId("view-1".into());
        assert_eq!(cursor.shown(), None);
        let mark = cursor.mark("t1");
        cursor.show(mark, "t1", &page, Pointer::Press([10., 20.]));
        assert_eq!(cursor.shown(), shown("t1", [10., 20.], true));

        // A drag step that started before a takeover answers after it.
        let stale = cursor.mark("t1");
        cursor.clear("t1");
        cursor.show(stale, "t1", &page, Pointer::Drag([30., 20.]));
        assert_eq!(cursor.shown(), None);
        // The releases the service sends for the interrupted drag start
        // after the clear: a release never shows a hidden cursor.
        cursor.show(cursor.mark("t1"), "t1", &page, Pointer::Release([30., 20.]));
        cursor.show(cursor.mark("t1"), "t1", &page, Pointer::Lift);
        assert_eq!(cursor.shown(), None);

        // A clear before the tab's first event counts, too.
        let early = cursor.mark("t2");
        cursor.clear("t2");
        cursor.show(early, "t2", &page, Pointer::Move([1., 1.]));
        assert_eq!(cursor.shown(), None);

        // The next gesture shows the cursor again.
        cursor.show(cursor.mark("t1"), "t1", &page, Pointer::Move([5., 6.]));
        assert_eq!(cursor.shown(), shown("t1", [5., 6.], false));
    }

    #[test]
    fn one_tab_has_the_cursor_and_only_its_clear_hides_it() {
        let cursor = AgentCursor::new();
        let (first, second) = (TabId("view-1".into()), TabId("view-2".into()));
        let aim = Pointer::Aim([40., 50.], [0., 0., 100., 100.]);
        cursor.show(cursor.mark("t1"), "t1", &first, aim);
        cursor.show(cursor.mark("t1"), "t1", &first, Pointer::Press([40., 50.]));
        // Another tab navigating or closing leaves it.
        cursor.clear("t2");
        assert_eq!(cursor.shown(), shown("t1", [40., 50.], true));
        // A held button released where the pointer is.
        cursor.show(cursor.mark("t1"), "t1", &first, Pointer::Lift);
        assert_eq!(cursor.shown(), shown("t1", [40., 50.], false));
        // Input in another tab moves the cursor there, without the press.
        cursor.show(cursor.mark("t1"), "t1", &first, Pointer::Press([40., 50.]));
        cursor.show(cursor.mark("t2"), "t2", &second, Pointer::Move([7., 8.]));
        assert_eq!(cursor.shown(), shown("t2", [7., 8.], false));
        // The first tab's clear no longer concerns it.
        cursor.clear("t1");
        assert_eq!(cursor.shown(), shown("t2", [7., 8.], false));
    }

    /// #603: the shared tab's agent went on in a tab its page opened.
    #[test]
    fn a_grants_end_hides_its_cursor_in_any_tab_and_no_other_agents() {
        let cursor = AgentCursor::new();
        let page = TabId("view-1".into());
        let show = |tab: &str, grant, pointer| {
            cursor.show(cursor.mark(tab).of(grant), tab, &page, pointer);
        };
        show("child", Some("a"), Pointer::Move([1., 2.]));
        cursor.end_grant("b");
        assert_eq!(cursor.shown(), shown("child", [1., 2.], false));
        // A call that was running, or waited in the host's queue.
        let running = cursor.mark("child").of(Some("a"));
        cursor.end_grant("a");
        assert_eq!(cursor.shown(), None);
        cursor.show(running, "child", &page, Pointer::Move([3., 4.]));
        show("t1", Some("a"), Pointer::Move([3., 4.]));
        assert_eq!(cursor.shown(), None);

        // The tab's last agent has the pointer. The release the service
        // sends for one that left changes nothing about that.
        show("t1", Some("c"), Pointer::Move([5., 6.]));
        show("t1", Some("d"), Pointer::Press([7., 8.]));
        cursor.end_grant("c");
        show("t1", None, Pointer::Lift);
        assert_eq!(cursor.shown(), shown("t1", [7., 8.], false));
        cursor.end_grant("d");
        assert_eq!(cursor.shown(), None);

        // An agent without a grant keeps its pointer.
        show("t1", None, Pointer::Move([9., 9.]));
        cursor.end_grant("e");
        assert_eq!(cursor.shown(), shown("t1", [9., 9.], false));
    }

    #[test]
    fn a_drag_that_takes_the_cursor_back_is_still_pressed() {
        let cursor = AgentCursor::new();
        let (first, second) = (TabId("view-1".into()), TabId("view-2".into()));
        // Two agents at once: one holds a drag while the other hovers.
        cursor.show(cursor.mark("t1"), "t1", &first, Pointer::Press([40., 50.]));
        cursor.show(cursor.mark("t2"), "t2", &second, Pointer::Move([7., 8.]));
        cursor.show(cursor.mark("t1"), "t1", &first, Pointer::Drag([60., 50.]));
        assert_eq!(cursor.shown(), shown("t1", [60., 50.], true));
        cursor.show(
            cursor.mark("t1"),
            "t1",
            &first,
            Pointer::Release([60., 50.]),
        );
        assert_eq!(cursor.shown(), shown("t1", [60., 50.], false));
    }

    #[test]
    fn hiding_ref_cues_leaves_pointer_input_visible() {
        let cursor = AgentCursor::new();
        let page = TabId("view-1".into());
        let mark = cursor.mark("t1");
        let aim = Pointer::Aim([40., 50.], [0., 0., 100., 100.]);
        let delay = cursor.show_ref(mark, "t1", &page, aim);
        assert!(!delay.is_zero());
        cursor.hide_ref("t1");
        assert_eq!(cursor.shown(), None);
        cursor.show(mark, "t1", &page, aim);
        cursor.hide_ref("t1");
        assert_eq!(cursor.shown(), shown("t1", [40., 50.], false));

        cursor.clear("t1");
        assert!(cursor.show_ref(mark, "t1", &page, aim).is_zero());
        cursor.show_ref(mark, "t1", &page, Pointer::Press([40., 50.]));
        assert_eq!(
            cursor.shown(),
            None,
            "a cleared ref action cannot reshow it"
        );
    }

    #[test]
    fn an_edit_made_while_hidden_times_the_next_ref_action() {
        let path = std::env::temp_dir().join(format!(
            "clast-agent-cursor-{}-{}.json",
            std::process::id(),
            line!()
        ));
        let cursor = AgentCursor::new();
        cursor.watch_settings(Some(path.clone()));
        let page = TabId("view-1".into());
        let aim = Pointer::Aim([40., 50.], [0., 0., 100., 100.]);
        let mark = cursor.mark("t1");
        assert!(cursor.show_ref(mark, "t1", &page, aim) < Duration::from_millis(500));
        cursor.clear("t1");

        // No overlay frame runs in between: the cursor is hidden.
        std::fs::write(&path, r#"{ "motion": { "fade_in": 1 } }"#).unwrap();
        std::thread::sleep(Duration::from_secs_f64(POLL));
        let mark = cursor.mark("t1");
        let delay = cursor.show_ref(mark, "t1", &page, aim);
        std::fs::remove_file(&path).unwrap();
        assert!(delay >= Duration::from_secs(1), "{delay:?}");
    }
}
