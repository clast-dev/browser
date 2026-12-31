//! Watching a headless agent tab live (#9): the service streams the tab's
//! viewport and the page area shows the newest frame, scaled to fit, in
//! place of the window's own tab. A frame the shell has not drawn yet is
//! replaced by a newer one, never queued behind it.
//!
//! Driving it (#10): a click, scroll or key in the frame goes to the page
//! at the point it shows. The first takes the tab from the agents; the
//! banner's Hand back, or the watch ending, gives it back.
//!
//! Typing (#14): text keys go on to the window's input method, so dead
//! keys and input methods compose as in any Mac text field; [`PageKeys`]
//! hands the page the composition and the committed text. ⌘ editing
//! shortcuts reach the page, and copy and paste use the Mac clipboard,
//! only while the person drives.

mod files;
mod notes;
mod personal;

use std::cell::{Cell, RefCell};
use std::ops::Range;
use std::ptr::NonNull;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use block2::RcBlock;
use clast_browser_sdk::{AnyEndpoint, DriveInput, Endpoint, LocalEndpoint, Popup, Tab};
use clast_browser_view::personal::{TabId, service_tab};
use gpui::{
    Bounds, Context, EntityInputHandler, FocusHandle, Pixels, Subscription, UTF16Selection, Window,
};
use objc2::{MainThreadMarker, Message as _, rc::Retained, runtime::AnyObject};
use objc2_app_kit::{
    NSApplication, NSEvent, NSEventMask, NSEventModifierFlags, NSEventType, NSImage,
    NSImageScaling, NSImageView, NSPasteboard, NSPasteboardTypeString, NSResponder, NSTextView,
    NSView, NSWindowOrderingMode,
};
use objc2_foundation::{NSData, NSString};
use tokio::sync::{mpsc, oneshot};

use super::page_slot::{self, FILL};
use super::show::Showing;
use super::{Command, Shell, Update, popup};
use crate::TabRow;
use crate::drive::{
    Modifiers, PageCursor, ViewEvent, ViewFocus, ViewInput, page_point, page_point_clamped,
};
use crate::ui::servers::{ServerId, ServerTab};
use crate::watched_input::Composer;

// The loop that shows and drives a watched tab is the kit's (#525); the
// shell keeps its names for what goes in and comes out of it.
pub(super) use self::files::{FilesStart, Said, ToSession, WatchedFiles};
use self::notes::Pointer;
pub(super) use self::notes::{NotesStart, Unfinished, WatchedNotes};
pub(super) use clast_browser_kit::tab_control::sdk::drive_failed;
use clast_browser_kit::tab_control::sdk::{Driver, Watched};
use clast_browser_kit::tab_control::{self, CopyDone, Window as _};
pub(super) use clast_browser_kit::tab_control::{
    Command as DriveCommand, Frame, Update as WatchUpdate,
};

/// The newest frame not yet drawn. One slot per watch, so a frame of an
/// earlier watch is never drawn for a later one.
#[derive(Default)]
pub(super) struct FrameSlot(Mutex<Option<Frame>>);

impl FrameSlot {
    /// Keeps `frame` in place of an undrawn frame; true when the slot was
    /// empty, so the shell needs telling.
    pub(super) fn put(&self, frame: Frame) -> bool {
        self.lock().replace(frame).is_none()
    }

    fn take(&self) -> Option<Frame> {
        self.lock().take()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<Frame>> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// Starts a watch, replacing the connection's earlier one.
pub(super) struct WatchStart {
    pub(super) session: String,
    /// When the session was made ([`Shell::session_made`]).
    pub(super) created_ms: Option<u64>,
    pub(super) tab: Tab,
    pub(super) slot: Arc<FrameSlot>,
    /// Closes when the shell drops its [`Watching`]: the stream stops
    /// then, without a command that a full action queue could lose.
    pub(super) stop: oneshot::Receiver<()>,
    /// The person's input in the view, sent from AppKit's event monitor.
    pub(super) drive: mpsc::UnboundedReceiver<DriveCommand>,
    /// Answers the session's downloads and file pickers, unless a task does.
    pub(super) files: Option<FilesStart>,
}

impl From<WatchStart> for Command {
    fn from(start: WatchStart) -> Self {
        Self::Watch(start)
    }
}

/// The running stream, on the connection's runtime. Dropping it hangs up,
/// which unwatches and hands a driven tab back.
pub(super) struct Stream(tokio::task::JoinHandle<()>);

impl Drop for Stream {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// The stream's side of the window, for [`tab_control::run`]: the frame
/// slot the shell draws from, its update channel and the Mac clipboard.
struct StreamWindow {
    slot: Arc<FrameSlot>,
    updates: mpsc::Sender<Update>,
}

impl tab_control::Screen for StreamWindow {
    fn put_frame(&self, frame: Frame) -> bool {
        self.slot.put(frame)
    }
}

impl tab_control::Window for StreamWindow {
    async fn update(&self, update: WatchUpdate) -> bool {
        let update = Update::Watch(self.slot.clone(), update);
        self.updates.send(update).await.is_ok()
    }

    fn copied(&self, text: &str, _after_copy: bool) {
        // Nothing selected keeps the clipboard as it was.
        if !text.is_empty() {
            set_clipboard_text(text);
        }
    }

    fn paste_text(&self, held: Option<String>, _after_copy: bool) -> Option<String> {
        held.or_else(clipboard_text)
    }
}

impl Stream {
    pub(super) fn start(
        endpoint: &Endpoint,
        mut start: WatchStart,
        updates: mpsc::Sender<Update>,
    ) -> Self {
        if let Some(files) = start.files.take() {
            // Not a part of the stream: a download goes on without it.
            tokio::spawn(files.run(endpoint.clone(), updates.clone()));
        }
        let endpoint = LocalEndpoint::from(endpoint).for_session(&start.session, start.created_ms);
        Self(tokio::spawn(start.run(endpoint, updates)))
    }
}

impl WatchStart {
    /// Shows the tab of the service at `endpoint`, which is for its session
    /// alone, and drives it, until the person stops or the watch ends.
    pub(super) async fn run(self, endpoint: impl Into<AnyEndpoint>, updates: mpsc::Sender<Update>) {
        let Self {
            session,
            created_ms: _,
            tab,
            slot,
            stop,
            mut drive,
            files: _,
        } = self;
        let endpoint = endpoint.into();
        let mut frames = Watched::new(endpoint.clone(), session.clone(), tab.clone());
        // Its own owner connection: closing it hands the tab back, so
        // aborting this task mid-input needs no cleanup.
        let mut driver = Driver::new(endpoint, session, tab);
        let window = StreamWindow { slot, updates };
        let watched = tab_control::run(&mut frames, &mut driver, &window, &mut drive);
        // The person stopped: dropping the stream hangs up.
        let ended = tokio::select! {
            _ = stop => return,
            ended = watched => ended,
        };
        if let Err(message) = ended {
            window.update(WatchUpdate::Ended(message)).await;
        }
    }
}

/// The server a watched tab is on. Its session and tab ids can be those of
/// other ones here.
pub(super) struct OnServer {
    pub(super) id: ServerId,
    pub(super) name: String,
}

/// What the person is watching.
pub(super) struct Watching {
    pub(super) server: Option<OnServer>,
    pub(super) notes: WatchedNotes,
    pub(super) personal: bool,
    pub(super) session: String,
    /// As in [`WatchStart`].
    pub(super) created_ms: Option<u64>,
    pub(super) tab: Tab,
    pub(super) banner: String,
    /// Of a dialog that a personal tab's agent has yet to answer.
    pub(super) waiting: Option<String>,
    /// A personal tab's page crashed and no other has loaded yet.
    pub(super) crashed: bool,
    /// What went wrong on a personal tab, until the person goes on.
    pub(super) trouble: Option<String>,
    pub(super) slot: Arc<FrameSlot>,
    frame: Option<Frame>,
    /// To the stream, for the person's input ([`WatchStart::drive`]).
    pub(super) drive: mpsc::UnboundedSender<DriveCommand>,
    /// The person's input took the tab, and it is not handed back.
    pub(super) driving: bool,
    /// The cursor the page shows under the pointer while driven.
    cursor: PageCursor,
    /// Dropping it stops the stream ([`WatchStart::stop`]).
    _stop: oneshot::Sender<()>,
    /// The window answers for the agent's session meanwhile.
    files: Option<WatchedFiles>,
}

impl Watching {
    pub(super) fn personal(tab: Tab) -> (Self, WatchStart) {
        let slot = Arc::new(FrameSlot::default());
        let (stop, stopped) = oneshot::channel();
        let (drive, inputs) = mpsc::unbounded_channel();
        let start = WatchStart {
            session: String::new(),
            created_ms: None,
            tab: tab.clone(),
            slot: slot.clone(),
            stop: stopped,
            drive: inputs,
            files: None,
        };
        (
            Self {
                server: None,
                notes: WatchedNotes::on(service_tab(&TabId(tab.0.clone()))),
                personal: true,
                session: String::new(),
                created_ms: None,
                tab,
                banner: "Chromium · Personal · Separate sign-ins. WebKit tools unavailable.".into(),
                waiting: None,
                crashed: false,
                trouble: None,
                slot,
                frame: None,
                drive,
                driving: true,
                cursor: PageCursor::Arrow,
                _stop: stop,
                files: None,
            },
            start,
        )
    }
}

/// The frame, drawn by AppKit over the page area: a GPUI image would keep
/// every frame in its image cache. While it shows, an event monitor turns
/// the person's clicks, scrolls and keys in it into drive input.
#[derive(Default)]
pub(super) struct WatchView {
    shown: Option<Shown>,
    /// The stream last told its page area, and what it was told
    /// ([`DriveCommand::View`]).
    viewed: Option<(mpsc::UnboundedSender<DriveCommand>, DriveCommand)>,
    keys: Rc<KeyState>,
}

/// Whose the keys are, shared by the event monitor and [`PageKeys`] on the
/// main thread.
#[derive(Default)]
pub(super) struct KeyState {
    /// The person clicked into the frame last: keys go to the page.
    page: Cell<bool>,
    /// The input method is composing for the page.
    composing: Cell<bool>,
}

struct Shown {
    image: Arc<[u8]>,
    target: Rc<RefCell<Target>>,
    _monitor: InputMonitor,
}

/// What the event monitor needs to place and send the person's input.
struct Target {
    view: Retained<NSImageView>,
    css_size: Option<[f64; 2]>,
    drive: Option<mpsc::UnboundedSender<DriveCommand>>,
    focus: ViewFocus,
    keys: Rc<KeyState>,
    /// The window's first responder when the keys went to the page: keys
    /// stay with the window once AppKit moves it.
    responder: Option<Retained<NSResponder>>,
    /// Key presses since a click into the frame, held until the page's
    /// text input has the window's focus ([`WatchView::keys_given`]): sent
    /// on before that, text would reach the field focused earlier.
    queued: Option<Vec<Retained<NSEvent>>>,
    /// The last copy sent, until it has written the clipboard.
    copying: Option<CopyDone>,
    /// The display density last sent ([`DriveCommand::Density`]); 1 until
    /// a press on a denser display.
    density: f64,
    /// The dismiss count last sent ([`DriveCommand::Dismissed`]); `None`
    /// until the first input to the stream.
    dismissed: Option<u64>,
    /// The person annotates: the picker has the pointer, not the page.
    pointer: Option<Pointer>,
}

impl Target {
    /// Whether the frame is the topmost view under the event.
    fn under(&self, event: &NSEvent) -> bool {
        let content = self.view.window().and_then(|w| w.contentView());
        content
            .and_then(|content| {
                // SAFETY: AppKit's superview is read on the main thread.
                let parent = unsafe { content.superview() };
                let at = event.locationInWindow();
                content.hitTest(parent.map_or(at, |view| view.convertPoint_fromView(at, None)))
            })
            .is_some_and(|hit| hit.isDescendantOf(&self.view))
    }

    /// The event's point in the view from its top left corner, and the
    /// view's size.
    fn view_point(&self, event: &NSEvent) -> ([f64; 2], [f64; 2]) {
        let at = self
            .view
            .convertPoint_fromView(event.locationInWindow(), None);
        let bounds = self.view.bounds();
        let x = at.x - bounds.origin.x;
        let y = match self.view.isFlipped() {
            true => at.y - bounds.origin.y,
            false => bounds.origin.y + bounds.size.height - at.y,
        };
        ([x, y], [bounds.size.width, bounds.size.height])
    }

    /// The page point under the event, when it lands on the drawn frame.
    fn page_point(&self, event: &NSEvent) -> Option<[f64; 2]> {
        let (point, view) = self.view_point(event);
        page_point(point, view, self.css_size?)
    }

    /// The page point nearest the event, for a press that left the frame.
    fn clamped_point(&self, event: &NSEvent) -> Option<[f64; 2]> {
        let (point, view) = self.view_point(event);
        page_point_clamped(point, view, self.css_size?)
    }

    /// The pixels per point of the display the view is on.
    fn backing(&self) -> f64 {
        self.view.window().map_or(1.0, |w| w.backingScaleFactor())
    }

    /// What `event` does, or `None` when the window keeps it.
    fn input(&mut self, event: &NSEvent) -> Option<ViewInput> {
        let responder = self.view.window().and_then(|w| w.firstResponder());
        let text;
        let event = match event.r#type() {
            NSEventType::KeyDown => {
                let ptr = |r: &Option<Retained<NSResponder>>| r.as_ref().map(Retained::as_ptr);
                if ptr(&self.responder) != ptr(&responder) {
                    self.focus.keys = false;
                }
                let flags = event.modifierFlags();
                text = event
                    .characters()
                    .map(|s| s.to_string())
                    .unwrap_or_default();
                ViewEvent::Key {
                    code: event.keyCode(),
                    text: &text,
                    held: Modifiers {
                        command: flags.contains(NSEventModifierFlags::Command),
                        control: flags.contains(NSEventModifierFlags::Control),
                        option: flags.contains(NSEventModifierFlags::Option),
                        shift: flags.contains(NSEventModifierFlags::Shift),
                    },
                    composing: self.keys.composing.get(),
                }
            }
            NSEventType::ScrollWheel => ViewEvent::Scroll {
                at: self.page_point(event),
                delta: [event.scrollingDeltaX(), event.scrollingDeltaY()],
                precise: event.hasPreciseScrollingDeltas(),
            },
            NSEventType::LeftMouseDown => {
                self.responder = responder;
                ViewEvent::MouseDown {
                    at: self.page_point(event),
                    clicks: event.clickCount(),
                }
            }
            NSEventType::LeftMouseDragged => ViewEvent::MouseDrag {
                at: self.clamped_point(event),
            },
            NSEventType::LeftMouseUp => ViewEvent::MouseUp {
                at: self.clamped_point(event),
            },
            _ => ViewEvent::MouseMove {
                at: self.page_point(event),
            },
        };
        let input = self.focus.input(event);
        self.keys.page.set(self.focus.keys);
        input
    }

    /// Sends the input `event` is; true when the window must not see it.
    /// Text keys go on to the window's input method ([`PageKeys`]).
    fn handle(&mut self, event: &NSEvent) -> bool {
        let ours = self.view.window().map(|w| w.windowNumber()) == Some(event.windowNumber());
        if !ours {
            return false;
        }
        if let Some(pointer) = &self.pointer {
            return pointer.handle(self, event);
        }
        let kind = event.r#type();
        if kind == NSEventType::KeyDown
            && let Some(queued) = &mut self.queued
        {
            queued.push(event.retain());
            return true;
        }
        let input = self.input(event);
        if kind == NSEventType::LeftMouseDown {
            // A click into the page holds the keys until its text input has
            // the focus; a click anywhere else drops what was held.
            let click = matches!(input, Some(ViewInput::Drive(DriveInput::Down { .. })));
            self.queued = click.then(Vec::new);
            // A press elsewhere ends a color input's picking, as in a page.
            popup::dismiss();
        }
        let (Some(input), Some(drive)) = (input, &self.drive) else {
            return false;
        };
        let command = match input {
            ViewInput::Drive(input) => {
                let dismissed = popup::dismissed();
                if self.dismissed != Some(dismissed) {
                    self.dismissed = Some(dismissed);
                    let _ = drive.send(DriveCommand::Dismissed(dismissed));
                }
                // The display's density goes ahead of a press; the tab
                // takes it once that gesture is over ([`DensityPlan`]).
                let backing = self.backing();
                if matches!(input, DriveInput::Down { .. }) && backing != self.density {
                    self.density = backing;
                    let _ = drive.send(DriveCommand::Density(backing));
                }
                DriveCommand::Input(input)
            }
            ViewInput::Copy { cut } => {
                let done = CopyDone::default();
                let earlier = self.copying.replace(done.clone());
                DriveCommand::Copy {
                    cut,
                    after_copy: earlier.is_some_and(|earlier| !earlier.get()),
                    done,
                }
            }
            // The clipboard as it is now, not when a slow page takes the
            // paste, unless a copy of ours is still to write it.
            ViewInput::Paste => match self.copying.as_ref().filter(|done| !done.get()) {
                Some(_) => DriveCommand::Paste {
                    held: None,
                    after_copy: true,
                },
                None => match clipboard_text() {
                    Some(held) => DriveCommand::Paste {
                        held: Some(held),
                        after_copy: false,
                    },
                    // Nothing to paste: as a browser does, nothing happens.
                    None => return true,
                },
            },
            ViewInput::Compose => return false,
        };
        // A hover is the window's too: its own cursor and hover follow it.
        drive.send(command).is_ok() && kind != NSEventType::MouseMoved
    }
}

/// The Mac clipboard's text, when it holds any.
fn clipboard_text() -> Option<String> {
    // SAFETY: AppKit's string pasteboard type is a process-lifetime constant.
    let string_type = unsafe { NSPasteboardTypeString };
    NSPasteboard::generalPasteboard()
        .stringForType(string_type)
        .map(|text| text.to_string())
        .filter(|text| !text.is_empty())
}

/// Puts `text` on the Mac clipboard, as a browser's copy does.
fn set_clipboard_text(text: &str) {
    let board = NSPasteboard::generalPasteboard();
    board.clearContents();
    // SAFETY: AppKit's string pasteboard type is a process-lifetime constant.
    let string_type = unsafe { NSPasteboardTypeString };
    board.setString_forType(&NSString::from_str(text), string_type);
}

/// The window's text input for the driven page (#14), registered while
/// the person watches. AppKit's input method calls it for the text keys
/// the event monitor lets through: it shows a dead key or an input
/// method's candidates in the page as a composition and commits the text.
/// Text arriving while the keys are the window's goes nowhere.
pub(super) struct PageKeys {
    pub(super) focus: FocusHandle,
    composer: Composer,
    keys: Rc<KeyState>,
    drive: Option<mpsc::UnboundedSender<DriveCommand>>,
    _blur: Subscription,
}

impl PageKeys {
    pub(super) fn new(keys: Rc<KeyState>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus = cx.focus_handle();
        // A composition left behind when the keys leave is cancelled in
        // the page, though the page no longer has the keys by then.
        let blur = cx.on_blur(&focus, window, |this, _, _| {
            this.keys.composing.set(false);
            if let (Some(_), Some(drive)) = (this.composer.cancel(), &this.drive) {
                let _ = drive.send(DriveCommand::CancelComposition);
            }
        });
        Self {
            focus,
            composer: Composer::default(),
            keys,
            drive: None,
            _blur: blur,
        }
    }

    /// Where the watched page's text goes; `None` stops it.
    pub(super) fn set_drive(&mut self, drive: Option<mpsc::UnboundedSender<DriveCommand>>) {
        if drive.is_none() {
            self.composer.cancel();
            self.keys.composing.set(false);
        }
        self.drive = drive;
    }

    fn send(&mut self, input: Option<DriveInput>) {
        self.keys.composing.set(!self.composer.marked().is_empty());
        if let (Some(input), Some(drive), true) = (input, &self.drive, self.keys.page.get()) {
            let _ = drive.send(DriveCommand::Input(input));
        }
    }

    fn marked_len(&self) -> usize {
        self.composer.marked().encode_utf16().count()
    }
}

impl EntityInputHandler for PageKeys {
    fn text_for_range(
        &mut self,
        _range: Range<usize>,
        adjusted_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        // Only the composition is known here, never the page's text.
        *adjusted_range = Some(0..self.marked_len());
        Some(self.composer.marked().to_owned())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.composer.selected(),
            reversed: false,
        })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        (!self.composer.marked().is_empty()).then(|| 0..self.marked_len())
    }

    fn unmark_text(&mut self, _window: &mut Window, _cx: &mut Context<Self>) {
        let input = self.composer.unmark();
        self.send(input);
    }

    fn replace_text_in_range(
        &mut self,
        _range: Option<Range<usize>>,
        text: &str,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        let input = self.composer.commit(text);
        self.send(input);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _range: Option<Range<usize>>,
        new_text: &str,
        new_selected_range: Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        let input = self.composer.mark(new_text, new_selected_range);
        self.send(input);
    }

    fn bounds_for_range(
        &mut self,
        _range_utf16: Range<usize>,
        element_bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        // The page's caret is unknown here: candidates show by the page.
        Some(element_bounds)
    }

    fn character_index_for_point(
        &mut self,
        _point: gpui::Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }
}

/// An AppKit local monitor for this app's events.
pub(super) struct InputMonitor(Retained<AnyObject>);

impl InputMonitor {
    pub(super) fn new(
        mask: NSEventMask,
        swallow: impl Fn(&NSEvent) -> bool + 'static,
    ) -> Option<Self> {
        let handler = RcBlock::new(move |event: NonNull<NSEvent>| {
            // SAFETY: AppKit lends the event for the duration of this callback.
            let event_ref = unsafe { event.as_ref() };
            if swallow(event_ref) {
                std::ptr::null_mut()
            } else {
                event.as_ptr()
            }
        });
        // SAFETY: The block returns the live event it was passed, or null
        // to swallow it.
        unsafe { NSEvent::addLocalMonitorForEventsMatchingMask_handler(mask, &handler) }.map(Self)
    }
}

impl Drop for InputMonitor {
    fn drop(&mut self) {
        // SAFETY: This is the monitor returned by AppKit at registration.
        unsafe { NSEvent::removeMonitor(&self.0) };
    }
}

impl WatchView {
    /// Tells a personal tab's stream the page area it shows in, when
    /// either changed; `drive` is `None` for any other. It goes ahead of the
    /// first frame, so the page is laid out for it.
    pub(super) fn tell_view(
        &mut self,
        window: &Window,
        slot: Bounds<Pixels>,
        drive: Option<&mpsc::UnboundedSender<DriveCommand>>,
    ) {
        let Some(drive) = drive else {
            self.viewed = None;
            return;
        };
        let size = [slot.size.width, slot.size.height].map(|side| f64::from(f32::from(side)));
        if size.iter().any(|side| *side < 1.0) {
            return;
        }
        let scale = f64::from(window.scale_factor());
        let view = DriveCommand::View { size, scale };
        let told = self
            .viewed
            .as_ref()
            .is_some_and(|(to, told)| to.same_channel(drive) && *told == view);
        if !told && drive.send(view.clone()).is_ok() {
            self.viewed = Some((drive.clone(), view));
        }
    }

    /// Shows `frame` over the page area's `slot`, sending the person's
    /// input there to `drive`, or removes the view. Scrolls go to the page
    /// only while the person is `driving` it.
    pub(super) fn layout(
        &mut self,
        window: &Window,
        slot: Bounds<Pixels>,
        frame: Option<&Frame>,
        drive: Option<&mpsc::UnboundedSender<DriveCommand>>,
        driving: bool,
        mut pointer: Option<Pointer>,
    ) {
        let (Some(frame), Some(chrome)) = (frame, page_slot::chrome_view(window)) else {
            self.clear();
            return;
        };
        let rect = page_slot::slot_frame(slot, chrome.bounds(), chrome.isFlipped());
        if let Some(shown) = &self.shown {
            let mut target = shown.target.borrow_mut();
            target.css_size = frame.css_size;
            let same =
                matches!((&target.drive, drive), (Some(old), Some(new)) if old.same_channel(new));
            if !same {
                // A new stream has seen no dismiss count yet.
                target.dismissed = None;
            }
            target.drive = drive.cloned();
            target.focus.driving = driving;
            target.pointer = pointer.take();
            if target.view.frame() != rect {
                target.view.setFrame(rect);
            }
            if Arc::ptr_eq(&shown.image, &frame.image) {
                return;
            }
        }
        let mtm = MainThreadMarker::new().expect("the page area lays out on AppKit");
        let Some(image) = NSImage::initWithData(mtm.alloc(), &NSData::with_bytes(&frame.image))
        else {
            return;
        };
        let shown = match self.shown.take() {
            Some(shown) => shown,
            None => {
                let view = NSImageView::initWithFrame(mtm.alloc(), rect);
                view.setImageScaling(NSImageScaling::ScaleProportionallyUpOrDown);
                view.setAutoresizingMask(FILL);
                page_slot::round_corners(&view, f64::from(f32::from(super::theme::RADIUS_MD)));
                chrome.addSubview_positioned_relativeTo(&view, NSWindowOrderingMode::Above, None);
                let target = Rc::new(RefCell::new(Target {
                    view,
                    css_size: frame.css_size,
                    drive: drive.cloned(),
                    focus: ViewFocus::new(driving),
                    keys: self.keys.clone(),
                    responder: None,
                    queued: None,
                    copying: None,
                    density: 1.0,
                    dismissed: None,
                    pointer,
                }));
                let mask = NSEventMask::LeftMouseDown
                    | NSEventMask::LeftMouseDragged
                    | NSEventMask::LeftMouseUp
                    | NSEventMask::MouseMoved
                    | NSEventMask::ScrollWheel
                    | NSEventMask::KeyDown;
                let input = target.clone();
                let Some(monitor) =
                    InputMonitor::new(mask, move |event| input.borrow_mut().handle(event))
                else {
                    target.borrow().view.removeFromSuperview();
                    return;
                };
                Shown {
                    image: frame.image.clone(),
                    target,
                    _monitor: monitor,
                }
            }
        };
        shown.target.borrow().view.setImage(Some(&image));
        self.shown = Some(Shown {
            image: frame.image.clone(),
            ..shown
        });
    }

    /// The view that draws the frames, while one shows.
    pub(super) fn view(&self) -> Option<Retained<NSView>> {
        let shown = self.shown.as_ref()?;
        Some(Retained::into_super(Retained::into_super(
            shown.target.borrow().view.clone(),
        )))
    }

    /// What the event monitor and [`PageKeys`] share.
    pub(super) fn keys(&self) -> Rc<KeyState> {
        self.keys.clone()
    }

    /// Whether the person's last click was in the frame, so keys go to
    /// the page.
    pub(super) fn page_has_keys(&self) -> bool {
        self.keys.page.get()
    }

    /// The keys went to the page by a click, and the window's first
    /// responder is now the one that takes its text: a later change of
    /// it takes the keys back for the window.
    /// Keys held since the click go to the app's event queue again, ahead
    /// of anything typed since and in their order, now to the page.
    pub(super) fn keys_given(&mut self) {
        let Some(shown) = &self.shown else { return };
        let mut target = shown.target.borrow_mut();
        target.responder = target.view.window().and_then(|w| w.firstResponder());
        let queued = target.queued.take().unwrap_or_default();
        drop(target);
        let mtm = MainThreadMarker::new().expect("focus moves on AppKit");
        let app = NSApplication::sharedApplication(mtm);
        // Posted, not sent: GPUI is mid-update here and takes them later.
        for event in queued.iter().rev() {
            app.postEvent_atStart(event, true);
        }
    }

    pub(super) fn focus_page(&mut self) {
        let Some(shown) = &self.shown else { return };
        shown.target.borrow_mut().focus.keys = true;
        self.keys.page.set(true);
        self.keys_given();
    }

    /// Keys stay with the window until the person focuses the frame again.
    pub(super) fn blur(&mut self) {
        if let Some(shown) = &self.shown {
            let mut target = shown.target.borrow_mut();
            target.focus.keys = false;
            target.queued = None;
        }
        self.keys.page.set(false);
    }

    pub(super) fn clear(&mut self) {
        if let Some(shown) = self.shown.take() {
            shown.target.borrow().view.removeFromSuperview();
            popup::dismiss();
        }
        self.keys.page.set(false);
    }

    /// Shows the popup the page would have opened, over the frame; the
    /// person's pick goes to `drive`.
    fn show_popup(&self, popup: Popup, drive: &mpsc::UnboundedSender<DriveCommand>) {
        let Some(shown) = &self.shown else { return };
        let target = shown.target.borrow();
        if let Some(css) = target.css_size {
            popup::show(popup, target.view.clone(), css, drive.clone());
        }
    }
}

impl Shell {
    /// Shows `tab` of the headless session `session` live in the page
    /// area: a tab this app hosts out of sight as its own view (#23), any
    /// other as the service's stream.
    pub fn watch_tab(&mut self, session: String, tab: Tab, banner: String, cx: &mut Context<Self>) {
        if self.watched_here() == Some((&session, &tab)) {
            return;
        }
        self.recording.stop(cx);
        self.reset_address_edit(cx);
        // Another tab of the same session leaves its open questions alone.
        let shown = self.showing.as_mut().filter(|s| s.session == session);
        let answers = shown.and_then(|showing| showing.files.take());
        self.stop_showing();
        self.sessions.waking = None;
        if let Some(host) = super::engine_host::backstaged(cx, &session) {
            self.keep_unfinished_note(cx);
            self.watching = None;
            let files = answers.filter(WatchedFiles::runs).or_else(|| {
                let made = self.session_made(&session, cx);
                let (files, start) = FilesStart::new(session.clone(), made);
                self.send(start, cx).then_some(files)
            });
            let mut showing = Showing::new(session, tab, banner, host, cx);
            showing.files = files;
            self.showing = Some(showing);
            cx.notify();
            return;
        }
        // A space no app hosts now, after the app or the service restarted:
        // shown once the service handed it to this app.
        if self.is_space(&session, cx) {
            self.keep_unfinished_note(cx);
            self.watching = None;
            let key = self.sessions.view.read(cx).key(&session);
            if self.revive(&session, cx)
                && let Some(key) = key
            {
                self.sessions.waking = Some((key, tab, banner));
            }
            cx.notify();
            return;
        }
        self.stream(None, session, tab, banner, cx);
    }

    /// Shows a tab of an agent on a server live. The app is no host there, so
    /// it is always a stream.
    pub(super) fn watch_server_tab(&mut self, on: &ServerTab, cx: &mut Context<Self>) {
        let shown = self.watched_server().is_some_and(|now| now.id == on.server);
        if shown && self.watched() == Some((&on.session.id, &on.tab)) {
            return;
        }
        self.recording.stop(cx);
        self.reset_address_edit(cx);
        self.stop_showing();
        self.sessions.waking = None;
        let (session, tab, banner) = (on.session.id.clone(), on.tab.clone(), on.banner.clone());
        self.stream(Some(on), session, tab, banner, cx);
    }

    /// The connection to this computer's service has no part in it: it can end
    /// and come back meanwhile. The stream ends with [`Watching`].
    fn stream_from_server(
        &mut self,
        on: &ServerTab,
        start: WatchStart,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(servers) = &self.servers else {
            return false;
        };
        let tasks = servers.view.read(cx).tasks(cx);
        tasks.spawn(start.run(on.endpoint.clone(), self.server_updates.clone()));
        // What went wrong with the tab before is over. What the window says
        // about this computer's service is not.
        if let Some((before, _)) = self.watch_error {
            self.forget_watch_error(before);
        }
        cx.notify();
        true
    }

    fn stream(
        &mut self,
        on: Option<&ServerTab>,
        session: String,
        tab: Tab,
        banner: String,
        cx: &mut Context<Self>,
    ) {
        let slot = Arc::new(FrameSlot::default());
        let (stop, stopped) = oneshot::channel();
        let (drive, inputs) = mpsc::unbounded_channel();
        let created_ms = match on {
            Some(on) => Some(on.session.created_ms),
            None => self.session_made(&session, cx),
        };
        // Another tab of the same session leaves its open questions alone.
        let same = |w: &&Watching| w.server.is_none() && on.is_none() && w.session == session;
        let before = self.watching.as_ref().filter(same);
        let runs = before.is_some_and(|w| w.files.as_ref().is_some_and(WatchedFiles::runs));
        // Nobody here answers for the files of a server's page.
        let answers = !runs && on.is_none();
        let files = || FilesStart::new(session.clone(), created_ms);
        let (files, start_files) = answers.then(files).unzip();
        let start = WatchStart {
            session: session.clone(),
            created_ms,
            tab: tab.clone(),
            slot: slot.clone(),
            stop: stopped,
            drive: inputs,
            files: start_files,
        };
        let started = match on {
            Some(on) => self.stream_from_server(on, start, cx),
            None => self.send(start, cx),
        };
        // Refused, the watch goes on, and so does what is written in it.
        if started {
            self.keep_unfinished_note(cx);
            let before = self.watching.take().filter(|_| on.is_none());
            let before = before.and_then(|watch| watch.files);
            self.notes_visible &= on.is_none();
            self.watching = Some(Watching {
                server: on.map(|on| OnServer {
                    id: on.server,
                    name: on.name.clone(),
                }),
                files: files.or(before),
                notes: match on {
                    Some(_) => WatchedNotes::default(),
                    None => WatchedNotes::on(tab.clone()),
                },
                personal: false,
                session,
                created_ms,
                tab,
                banner,
                waiting: None,
                crashed: false,
                trouble: None,
                slot,
                frame: None,
                drive,
                driving: false,
                cursor: PageCursor::Arrow,
                _stop: stop,
            });
            if self.notes_visible {
                self.start_watched_notes(cx);
            }
        }
    }

    /// Stops watching and shows the window's own tab again.
    pub fn stop_watching(&mut self, cx: &mut Context<Self>) {
        if self.watching.is_some() {
            self.recording.stop(cx);
            self.keep_unfinished_note(cx);
        }
        let waking = self.sessions.waking.take().is_some();
        if waking | self.watching.take().is_some() | self.stop_showing() {
            cx.notify();
        }
    }

    /// Shows the space's tab the person picked once this app hosts it.
    pub(super) fn show_woken(&mut self, cx: &mut Context<Self>) {
        if let Some((session, ..)) = &self.sessions.waking
            && super::engine_host::backstaged(cx, &session.id).is_some()
            && let Some((session, tab, banner)) = self.sessions.waking.take()
            // The list can have another session with the id by now.
            && self.session_made(&session.id, cx) == Some(session.created_ms)
        {
            self.watch_tab(session.id, tab, banner, cx);
        }
    }

    /// Parks the shown backstage tab now: an occluded window would lay
    /// out, and park it, only once it draws again. True if one showed.
    pub(super) fn stop_showing(&mut self) -> bool {
        self.guest.park();
        self.showing.take().is_some()
    }

    /// Gives the driven tab back to the agents; the watch goes on at the
    /// watch rate.
    pub fn hand_back_watched(&mut self, cx: &mut Context<Self>) {
        if let Some(showing) = &self.showing {
            showing.hand_back();
            cx.notify();
            return;
        }
        let Some(watching) = self.watching.as_mut().filter(|w| w.driving && !w.personal) else {
            return;
        };
        watching.driving = false;
        watching.cursor = PageCursor::Arrow;
        let _ = watching.drive.send(DriveCommand::HandBack);
        self.watch_view.blur();
        popup::dismiss();
        cx.notify();
    }

    /// The banner for watching `tab` of `session`, when the sessions
    /// section offers that tab.
    pub fn watch_offer(&self, session: &str, tab: &Tab, cx: &gpui::App) -> Option<String> {
        let groups = self.session_groups(cx);
        groups
            .active
            .iter()
            .chain(&groups.settled)
            .find(|row| row.id == session && row.watchable.contains(&tab.0))
            .map(crate::sessions::watch_banner)
    }

    /// What the person is watching, as session id and tab. Both are those of
    /// the service of [`Shell::watched_server`].
    pub fn watched(&self) -> Option<(&str, &Tab)> {
        self.watching
            .as_ref()
            .map(|w| (w.session.as_str(), &w.tab))
            .or_else(|| self.showing.as_ref().map(|s| (s.session.as_str(), &s.tab)))
    }

    /// [`Shell::watched`], for a tab of this computer's service.
    pub(super) fn watched_here(&self) -> Option<(&str, &Tab)> {
        self.watched().filter(|_| self.watched_server().is_none())
    }

    /// The server of the watched tab, if it is on one.
    pub(super) fn watched_server(&self) -> Option<&OnServer> {
        self.watching.as_ref()?.server.as_ref()
    }

    /// The watched tab's address, empty while it is not known; `None` while
    /// the window shows its own tab.
    pub(super) fn watched_url(&self) -> Option<&str> {
        let url = match (&self.watching, &self.showing) {
            (Some(watching), _) => watching.frame.as_ref().and_then(|f| f.url.as_deref()),
            (None, Some(showing)) => showing.page.as_ref().map(|page| page.url.as_str()),
            (None, None) => return None,
        };
        Some(url.filter(|url| *url != "about:blank").unwrap_or_default())
    }

    /// The window's own selected tab while its page is on screen, not a
    /// watched one.
    pub fn own_page(&self) -> Option<&TabRow> {
        self.frame
            .active()
            .filter(|_| self.watched().is_none() && self.home.is_none())
    }

    /// Whether the person drives the watched tab.
    pub fn driving(&self) -> bool {
        self.watching.as_ref().is_some_and(|w| w.driving)
            || self.showing.as_ref().is_some_and(Showing::driving)
    }

    /// Applies a stream's update; false when nothing on screen changed.
    pub(super) fn watch_update(
        &mut self,
        slot: &Arc<FrameSlot>,
        update: WatchUpdate,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(watching) = self
            .watching
            .as_mut()
            .filter(|w| Arc::ptr_eq(&w.slot, slot))
        else {
            return false;
        };
        // Whose service stopped, or which tab closed.
        let server = watching.server.as_ref().map(|on| on.id);
        let on = watching.server.as_ref().map(|on| on.name.clone());
        let told = |message: String| match on {
            Some(server) => format!("{server}: {message}"),
            None => message,
        };
        match update {
            WatchUpdate::Cursor(cursor) => {
                return watching.driving
                    && std::mem::replace(&mut watching.cursor, cursor) != cursor;
            }
            WatchUpdate::Popup(popup, dismissed) => {
                // A press elsewhere since the one it answers: it is stale.
                if watching.driving && dismissed == popup::dismissed() {
                    self.watch_view.show_popup(popup, &watching.drive);
                }
                return false;
            }
            WatchUpdate::Frame => {
                if let Some(frame) = slot.take() {
                    watching.frame = Some(frame);
                }
            }
            WatchUpdate::Driving => {
                watching.driving = true;
                // An earlier input that did not reach the tab.
                self.forget_watch_error(server);
            }
            WatchUpdate::Clicked => watching.trouble = None,
            // For a window that shows the tab's dialogs and holds its
            // popups; this one's drivers send none of them.
            WatchUpdate::Watched(_)
            | WatchUpdate::PopupClosed
            | WatchUpdate::LoadFailed(..)
            | WatchUpdate::Unsupported => return false,
            WatchUpdate::Dialog(took, message) => {
                watching.driving |= took;
                self.page_trouble(message);
            }
            WatchUpdate::DriveFailed(message) => {
                watching.driving = watching.personal;
                watching.cursor = PageCursor::Arrow;
                self.watch_view.blur();
                popup::dismiss();
                // The strip says that for as long as it is so.
                if message != crate::PERSONAL_CRASHED {
                    let message = told(message);
                    self.watch_error = Some((server, message.clone()));
                    self.page_trouble(message);
                }
            }
            WatchUpdate::Ended(message) => {
                self.recording.stop(cx);
                self.keep_unfinished_note(cx);
                self.watching = None;
                popup::dismiss();
                let message = told(message);
                self.watch_error = Some((server, message.clone()));
                self.error = Some(message);
            }
        }
        true
    }

    /// What went wrong with a watched tab on `server`, or on this computer, is
    /// over. An error about anything else stays.
    pub(super) fn forget_watch_error(&mut self, server: Option<ServerId>) {
        let ours = |(on, _): &mut (Option<ServerId>, String)| *on == server;
        if let Some((_, said)) = self.watch_error.take_if(ours) {
            self.error.take_if(|error| *error == said);
        }
    }

    /// Says what went wrong on the page on show: above a personal page in the
    /// strip, which is there anyway. A bar would take the page's height.
    pub(super) fn page_trouble(&mut self, message: String) {
        match &mut self.watching {
            Some(watch) if watch.personal => watch.trouble = Some(message),
            _ => self.error = Some(message),
        }
    }

    /// The person does something else: what went wrong before is over.
    pub(super) fn go_on(&mut self) {
        self.error = None;
        if let Some(watch) = &mut self.watching {
            watch.trouble = None;
        }
    }

    /// The cursor over the page area: the page's own while the person
    /// drives the watched tab.
    pub fn page_cursor(&self) -> Option<gpui::CursorStyle> {
        use gpui::CursorStyle;
        let watching = self.watching.as_ref().filter(|w| w.driving)?;
        Some(match watching.cursor {
            PageCursor::Arrow => CursorStyle::Arrow,
            PageCursor::Hand => CursorStyle::PointingHand,
            PageCursor::Text => CursorStyle::IBeam,
            PageCursor::Crosshair => CursorStyle::Crosshair,
            PageCursor::OpenHand => CursorStyle::OpenHand,
            PageCursor::ClosedHand => CursorStyle::ClosedHand,
            PageCursor::NotAllowed => CursorStyle::OperationNotAllowed,
            PageCursor::ResizeHorizontal => CursorStyle::ResizeLeftRight,
            PageCursor::ResizeVertical => CursorStyle::ResizeUpDown,
            PageCursor::ResizeDiagonalDown => CursorStyle::ResizeUpLeftDownRight,
            PageCursor::ResizeDiagonalUp => CursorStyle::ResizeUpRightDownLeft,
            PageCursor::Copy => CursorStyle::DragCopy,
            PageCursor::Link => CursorStyle::DragLink,
            PageCursor::ContextMenu => CursorStyle::ContextualMenu,
        })
    }

    /// The watched tab's newest frame drawn, a PNG or JPEG.
    pub fn watched_frame(&self) -> Option<&Arc<[u8]>> {
        self.shown_frame().map(|frame| &frame.image)
    }

    pub(super) fn shown_frame(&self) -> Option<&Frame> {
        self.watching.as_ref()?.frame.as_ref()
    }

    /// Where the watch view sends the person's input.
    pub(super) fn watch_drive(&self) -> Option<&mpsc::UnboundedSender<DriveCommand>> {
        self.watching.as_ref().map(|w| &w.drive)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use gpui::TestAppContext;

    use super::*;
    use crate::macos::Restarted;
    use crate::watched_notes::Done;

    /// The service restarts before anything of the watch connects.
    #[gpui::test]
    fn a_watch_never_reaches_a_session_that_got_the_id_since(cx: &mut TestAppContext) {
        cx.update(gpui_component::init);
        let mut restarted = Restarted::new();
        let (actions, mut commands) = mpsc::channel(8);
        let window = cx.add_window(|window, cx| {
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });
        let (session, tab) = (restarted.before.id.clone(), restarted.tab.clone());
        let listed = vec![restarted.before.clone()];
        window
            .update(cx, |shell, window, cx| {
                shell.connected = true;
                shell.update(Update::Sessions(Some(listed)), window, cx);
                shell.watch_tab(session, tab, "Watching".into(), cx);
                assert!(shell.start_watched_notes(cx));
                // As with a click while it connects.
                let drive = shell.watch_drive().unwrap();
                let click = DriveInput::Click {
                    x: 20.,
                    y: 20.,
                    count: 1,
                    extend: false,
                };
                drive.send(DriveCommand::Input(click)).unwrap();
            })
            .unwrap();
        let Ok(Command::Watch(mut watch)) = commands.try_recv() else {
            panic!("no watch");
        };
        let Ok(Command::WatchNotes(notes)) = commands.try_recv() else {
            panic!("no notes");
        };
        let files = watch.files.take().expect("the window answers for files");
        let (updates, mut told) = mpsc::channel(8);
        let endpoint = restarted.endpoint.clone();
        let within = Duration::from_secs(5);
        restarted.runtime.block_on(async {
            let answers = files.run(endpoint.clone(), updates.clone());
            let answers = tokio::time::timeout(within, answers);
            answers.await.expect("nobody is there to answer for");

            let _stream = Stream::start(&endpoint, watch, updates.clone());
            let ended = async {
                loop {
                    match told.recv().await {
                        Some(Update::Watch(_, WatchUpdate::Ended(why))) => break why,
                        Some(Update::Watch(_, WatchUpdate::DriveFailed(_))) => {}
                        _ => panic!("it shows or drives the tab"),
                    }
                }
            };
            let ended = tokio::time::timeout(within, ended).await;
            assert_eq!(ended.unwrap(), "The watched session ended.");

            notes.run(&endpoint, updates);
            match tokio::time::timeout(within, told.recv()).await {
                Ok(Some(Update::WatchNotes(_, update))) => {
                    assert_eq!(update.done, Done::Ended);
                    assert!(update.error.unwrap().contains("ended"));
                }
                _ => panic!("the notes go on"),
            }
        });
        restarted.is_untouched();
    }
}
