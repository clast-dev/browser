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

mod personal;

use std::cell::{Cell, RefCell};
use std::ops::Range;
use std::ptr::NonNull;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use block2::RcBlock;
use clast_browser_sdk::{Client, DriveInput, Endpoint, ErrorCode, Popup, Tab};
use gpui::{
    Bounds, Context, EntityInputHandler, FocusHandle, Pixels, Subscription, UTF16Selection, Window,
};
use objc2::{MainThreadMarker, Message as _, rc::Retained, runtime::AnyObject};
use objc2_app_kit::{
    NSApplication, NSEvent, NSEventMask, NSEventModifierFlags, NSEventType, NSImage,
    NSImageScaling, NSImageView, NSPasteboard, NSPasteboardTypeString, NSResponder, NSView,
    NSWindowOrderingMode,
};
use objc2_foundation::{NSData, NSString};
use tokio::sync::{mpsc, oneshot};

use super::page_slot::{self, FILL};
use super::show::Showing;
use super::{Command, Shell, Update, popup};
use crate::FrameTab;
use crate::drive::{
    Composer, DensityPlan, Modifiers, OpenPopup, PageCursor, ViewEvent, ViewFocus, ViewInput,
    merge, page_point, page_point_clamped,
};

/// A frame to draw: the encoded image (PNG or JPEG), the viewport it
/// shows, in CSS pixels, and the tab's address, when the service said.
#[derive(Clone)]
pub(super) struct Frame {
    pub(super) image: Arc<[u8]>,
    pub(super) css_size: Option<[f64; 2]>,
    pub(super) url: Option<String>,
}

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

/// What the watch view sends its stream for the person.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum DriveCommand {
    Input(DriveInput),
    /// Copies the page's selection to the Mac clipboard; `done` is set
    /// once it has, or has failed.
    Copy {
        cut: bool,
        done: CopyDone,
    },
    /// Pastes text the Mac clipboard held when ⌘V was pressed, or, with
    /// `None` for a ⌘V pressed while a copy still ran, what the clipboard
    /// holds once the stream takes it: the copied text.
    Paste(Option<String>),
    /// Cancels the page's composition while the person still drives; never
    /// takes the tab, so a cancel after Hand back leaves it to the agents
    /// (the service cancels on hand back itself).
    CancelComposition,
    /// The pixels per point of the display showing the frame: the tab
    /// renders at it from the person's next press until the hand back, so
    /// the frames are sharp (#15).
    Density(f64),
    /// The page area showing the tab: its size in points and its display's
    /// pixels per point. A personal tab is laid out for it (#397); an
    /// agent's keeps the viewport its agent works in.
    View {
        size: [f64; 2],
        scale: f64,
    },
    /// The count of [`popup::dismiss`]es as the inputs after it were sent:
    /// a popup one of them answers is shown only while no later dismiss
    /// (a press elsewhere) has come.
    Dismissed(u64),
    HandBack,
}

/// Folds the commands queued behind the first into as few as it can:
/// pointer moves and wheel deltas that piled up while a round trip ran
/// cost one more, so a drag or a fling never lags behind the hand.
fn coalesce(
    first: DriveCommand,
    queued: &mut mpsc::UnboundedReceiver<DriveCommand>,
) -> Vec<DriveCommand> {
    let mut batch = vec![first];
    while let Ok(next) = queued.try_recv() {
        let next = match (batch.last_mut(), next) {
            // Only the newest size of a window being resized counts.
            (Some(last @ DriveCommand::View { .. }), next @ DriveCommand::View { .. }) => {
                *last = next;
                continue;
            }
            (Some(DriveCommand::Input(last)), DriveCommand::Input(next)) => {
                match merge(last, next) {
                    Some(next) => DriveCommand::Input(next),
                    None => continue,
                }
            }
            (_, next) => next,
        };
        batch.push(next);
    }
    batch
}

/// Whether the input takes a tab nobody drives yet: a press or a key does,
/// the rest of a gesture, a scroll and a hover only drive a tab the person
/// already has (a hand back mid-gesture must not take it again).
fn takes_the_tab(input: &DriveInput) -> bool {
    !matches!(
        input,
        DriveInput::Move { .. }
            | DriveInput::Up { .. }
            | DriveInput::Wheel { .. }
            | DriveInput::Choose { .. }
            | DriveInput::Color { .. }
    )
}

/// Set when a [`DriveCommand::Copy`] has finished with the clipboard.
#[derive(Debug, Clone, Default)]
pub(super) struct CopyDone(Arc<std::sync::atomic::AtomicBool>);

impl CopyDone {
    fn set(&self) {
        self.0.store(true, std::sync::atomic::Ordering::Release);
    }

    fn get(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::Acquire)
    }
}

impl PartialEq for CopyDone {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

/// Starts a watch, replacing the connection's earlier one.
pub(super) struct WatchStart {
    pub(super) session: String,
    pub(super) tab: Tab,
    pub(super) slot: Arc<FrameSlot>,
    /// Closes when the shell drops its [`Watching`]: the stream stops
    /// then, without a command that a full action queue could lose.
    pub(super) stop: oneshot::Receiver<()>,
    /// The person's input in the view, sent from AppKit's event monitor.
    pub(super) drive: mpsc::UnboundedReceiver<DriveCommand>,
}

impl From<WatchStart> for Command {
    fn from(start: WatchStart) -> Self {
        Self::Watch(start)
    }
}

pub(super) enum WatchUpdate {
    /// The slot holds a frame to draw.
    Frame,
    /// The person's first input took the tab: the banner offers Hand back.
    Driving,
    /// A later click landed in the page: its keys go there again.
    Clicked,
    /// The cursor the page shows under the pointer.
    Cursor(PageCursor),
    /// The person's press would have opened this popup in the page, where
    /// no frame shows it (#15): the shell shows it, unless a dismiss came
    /// after the input it answers ([`DriveCommand::Dismissed`]).
    Popup(Popup, u64),
    /// The service refused the person's input; the tab is not driven.
    DriveFailed(String),
    /// The input landed and opened a dialog the view cannot show; the tab
    /// stays driven. True when it was the input that took the tab.
    Dialog(bool, String),
    /// The stream ended: the tab closed, its session ended, or the service
    /// refused or went away.
    Ended(String),
}

/// The running stream, on the connection's runtime. Dropping it hangs up,
/// which unwatches and hands a driven tab back.
pub(super) struct Stream(tokio::task::JoinHandle<()>);

impl Drop for Stream {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl Stream {
    pub(super) fn start(
        endpoint: &Endpoint,
        start: WatchStart,
        updates: mpsc::Sender<Update>,
    ) -> Self {
        let WatchStart {
            session,
            tab,
            slot,
            stop,
            mut drive,
        } = start;
        let endpoint = endpoint.clone();
        Self(tokio::spawn(async move {
            let stream = async {
                let mut watch = endpoint.watch(&session, &tab).await?;
                while let Some(shot) = watch.next().await? {
                    let frame = Frame {
                        image: shot.image.into(),
                        css_size: shot.css_size,
                        url: shot.url,
                    };
                    if slot.put(frame)
                        && updates
                            .send(Update::Watch(slot.clone(), WatchUpdate::Frame))
                            .await
                            .is_err()
                    {
                        return Ok(None);
                    }
                }
                Ok::<_, clast_browser_sdk::Error>(Some(
                    "The browser service closed the watch.".into(),
                ))
            };
            // Its own owner connection: closing it hands the tab back.
            let driving = async {
                let mut driver: Option<Client> = None;
                let mut density = DensityPlan::default();
                // A popup a press answered, shown once its button is up: a
                // menu shown under a held button would swallow the release.
                let mut pressed_popup: Option<Popup> = None;
                let mut open_popup = OpenPopup::default();
                let mut dismissed = 0;
                while let Some(first) = drive.recv().await {
                    for command in coalesce(first, &mut drive) {
                        let mut popup = None;
                        // The clipboard is read and written here, in command
                        // order: a paste after a copy pastes what it copied.
                        // Only while driving: a copy or paste never takes the tab.
                        let update = match (command, driver.as_mut()) {
                            (DriveCommand::Dismissed(count), _) => {
                                dismissed = count;
                                None
                            }
                            (DriveCommand::Copy { done, .. }, None) => {
                                done.set();
                                None
                            }
                            (DriveCommand::Paste(_) | DriveCommand::CancelComposition, None) => {
                                None
                            }
                            (DriveCommand::CancelComposition, Some(client)) => {
                                let cancel = DriveInput::Compose {
                                    text: String::new(),
                                    selection: None,
                                };
                                // A failure here surfaces on the next input.
                                let _ = client.drive(&session, &tab, cancel).await;
                                None
                            }
                            (DriveCommand::Copy { cut, done }, Some(client)) => {
                                let copied = client.drive_copy(&session, &tab, cut).await;
                                let update = match copied {
                                    // Nothing selected keeps the clipboard as it was.
                                    Ok(text) if text.is_empty() => None,
                                    Ok(text) => {
                                        set_clipboard_text(&text);
                                        None
                                    }
                                    Err(error) => {
                                        driver = None;
                                        Some(WatchUpdate::DriveFailed(drive_failed(&error)))
                                    }
                                };
                                done.set();
                                update
                            }
                            (DriveCommand::Paste(held), Some(client)) => {
                                match held.or_else(clipboard_text) {
                                    // Nothing to paste: as a browser does, nothing happens.
                                    None => None,
                                    Some(text) => {
                                        let paste = DriveInput::Paste { text };
                                        match client.drive(&session, &tab, paste).await {
                                            Ok(_) => None,
                                            Err(clast_browser_sdk::Error::DialogOpened(dialog)) => {
                                                Some(WatchUpdate::Dialog(
                                                    false,
                                                    dialog_notice(dialog.kind),
                                                ))
                                            }
                                            Err(error) => {
                                                driver = None;
                                                Some(WatchUpdate::DriveFailed(drive_failed(&error)))
                                            }
                                        }
                                    }
                                }
                            }
                            // Sent after the next gesture, below, so the
                            // press that follows lands on the layout it
                            // was aimed at.
                            (DriveCommand::Density(scale), _) => {
                                density
                                    .display(scale.clamp(1.0, clast_browser_sdk::MAX_DRIVE_SCALE));
                                None
                            }
                            (DriveCommand::View { .. }, _) => None,
                            (DriveCommand::Input(input), None) if !takes_the_tab(&input) => None,
                            // A pick for a popup this drive no longer has open.
                            (DriveCommand::Input(input), _) if !open_popup.admits(&input) => None,
                            (
                                DriveCommand::Input(
                                    pick @ (DriveInput::Choose { .. } | DriveInput::Color { .. }),
                                ),
                                Some(client),
                            ) => match client.drive(&session, &tab, pick).await {
                                Ok(()) => None,
                                // The popup closed meanwhile (another press,
                                // another page): there is nothing to set.
                                Err(error) if error.code() == Some(ErrorCode::NotInteractable) => {
                                    None
                                }
                                Err(clast_browser_sdk::Error::DialogOpened(dialog)) => {
                                    Some(WatchUpdate::Dialog(false, dialog_notice(dialog.kind)))
                                }
                                Err(error) => {
                                    driver = None;
                                    Some(WatchUpdate::DriveFailed(drive_failed(&error)))
                                }
                            },
                            (
                                DriveCommand::Input(DriveInput::Move {
                                    x,
                                    y,
                                    pressed: false,
                                }),
                                Some(client),
                            ) => match client.drive_hover(&session, &tab, [x, y]).await {
                                Ok(cursor) => {
                                    Some(WatchUpdate::Cursor(PageCursor::from_css(&cursor)))
                                }
                                Err(clast_browser_sdk::Error::DialogOpened(dialog)) => {
                                    Some(WatchUpdate::Dialog(false, dialog_notice(dialog.kind)))
                                }
                                Err(error) => {
                                    driver = None;
                                    Some(WatchUpdate::DriveFailed(drive_failed(&error)))
                                }
                            },
                            (DriveCommand::Input(input), _) => {
                                let first = driver.is_none();
                                let click = matches!(
                                    input,
                                    DriveInput::Click { .. } | DriveInput::Down { .. }
                                );
                                let (down, up) = (
                                    matches!(input, DriveInput::Down { .. }),
                                    matches!(input, DriveInput::Up { .. }),
                                );
                                let history =
                                    matches!(input, DriveInput::Back | DriveInput::Forward);
                                let sent = async {
                                    if driver.is_none() {
                                        driver = Some(endpoint.driver().await?);
                                        density.new_driver();
                                    }
                                    let driver = driver.as_mut().expect("connected above");
                                    open_popup.sending(&input);
                                    let sent =
                                        driver.drive_popups(&session, &tab, input.clone()).await;
                                    if sent.is_ok() {
                                        density.sent(&input);
                                        // After the first gesture, so it lands
                                        // on the layout it was aimed at.
                                        if let Some(scale) = density.due() {
                                            let change = DriveInput::Scale { scale };
                                            // Refused (behind an alert, say): it stays
                                            // due for the next gesture.
                                            if driver.drive(&session, &tab, change).await.is_ok() {
                                                density.applied(scale);
                                            }
                                        }
                                    }
                                    sent
                                };
                                let sent = sent.await.map(|answered| {
                                    if let Some(answered) = &answered {
                                        open_popup.answered(answered);
                                    }
                                    if down {
                                        pressed_popup = answered;
                                    } else if up {
                                        popup = answered.or(pressed_popup.take());
                                    } else {
                                        popup = answered;
                                    }
                                });
                                match sent {
                                    Ok(()) if first => Some(WatchUpdate::Driving),
                                    Ok(()) => click.then_some(WatchUpdate::Clicked),
                                    // The input landed and the page opened a
                                    // dialog: the person keeps the tab.
                                    Err(clast_browser_sdk::Error::DialogOpened(dialog)) => {
                                        Some(WatchUpdate::Dialog(first, dialog_notice(dialog.kind)))
                                    }
                                    // No history that way: the tab stays
                                    // with whoever has it.
                                    Err(error)
                                        if history
                                            && error.code()
                                                == Some(ErrorCode::NavigationFailed) =>
                                    {
                                        if first {
                                            driver = None;
                                        }
                                        None
                                    }
                                    Err(error) => {
                                        driver = None;
                                        Some(WatchUpdate::DriveFailed(drive_failed(&error)))
                                    }
                                }
                            }
                            (DriveCommand::HandBack, _) => {
                                if let Some(mut driver) = driver.take() {
                                    let _ = driver.drive_end(&session, &tab).await;
                                }
                                None
                            }
                        };
                        // Handed back or failed: no popup of that drive is
                        // shown or picked from.
                        if driver.is_none() {
                            pressed_popup = None;
                            open_popup.close();
                            popup = None;
                        }
                        let popup = popup.map(|popup| WatchUpdate::Popup(popup, dismissed));
                        for update in update.into_iter().chain(popup) {
                            if updates
                                .send(Update::Watch(slot.clone(), update))
                                .await
                                .is_err()
                            {
                                return;
                            }
                        }
                    }
                }
                std::future::pending().await
            };
            // The person stopped: dropping the stream hangs up.
            let ended = tokio::select! {
                _ = stop => return,
                () = driving => return,
                ended = stream => ended.unwrap_or_else(|error| Some(ended_message(&error))),
            };
            if let Some(message) = ended {
                let _ = updates
                    .send(Update::Watch(slot, WatchUpdate::Ended(message)))
                    .await;
            }
        }))
    }
}

fn ended_message(error: &clast_browser_sdk::Error) -> String {
    match error.code() {
        Some(ErrorCode::UnknownTab | ErrorCode::TabClosed) => "The watched tab closed.".into(),
        Some(ErrorCode::UnknownSession) => "The watched session ended.".into(),
        _ => format!("Watching stopped: {error}"),
    }
}

fn dialog_notice(kind: clast_browser_sdk::DialogKind) -> String {
    use clast_browser_sdk::DialogKind;
    let kind = match kind {
        DialogKind::Alert => "an alert",
        DialogKind::Confirm => "a confirm dialog",
        DialogKind::Prompt => "a prompt",
        DialogKind::BeforeUnload => "a leave-page dialog",
    };
    format!("The page opened {kind}. Hand the tab back so an agent can answer it.")
}

pub(super) fn drive_failed(error: &clast_browser_sdk::Error) -> String {
    match error.code() {
        Some(ErrorCode::UnderHumanControl) => "Someone else controls this tab.".into(),
        Some(ErrorCode::Unsupported) => "This tab's browser cannot be driven from here.".into(),
        _ => format!("Your input did not reach the tab: {error}"),
    }
}

/// What the person is watching.
pub(super) struct Watching {
    pub(super) personal: bool,
    pub(super) session: String,
    pub(super) tab: Tab,
    pub(super) banner: String,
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
}

impl Watching {
    pub(super) fn personal(tab: Tab) -> (Self, WatchStart) {
        let slot = Arc::new(FrameSlot::default());
        let (stop, stopped) = oneshot::channel();
        let (drive, inputs) = mpsc::unbounded_channel();
        let start = WatchStart {
            session: String::new(),
            tab: tab.clone(),
            slot: slot.clone(),
            stop: stopped,
            drive: inputs,
        };
        (Self {
            personal: true,
            session: String::new(),
            tab,
            banner: "Chromium · Personal · Separate sign-ins. Agent access, notes and WebKit tools unavailable.".into(),
            slot,
            frame: None,
            drive,
            driving: true,
            cursor: PageCursor::Arrow,
            _stop: stop,
        }, start)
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
}

impl Target {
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
                self.copying = Some(done.clone());
                DriveCommand::Copy { cut, done }
            }
            // The clipboard as it is now, not when a slow page takes the
            // paste, unless a copy of ours is still to write it.
            ViewInput::Paste => match self.copying.as_ref().filter(|done| !done.get()) {
                Some(_) => DriveCommand::Paste(None),
                None => match clipboard_text() {
                    Some(text) => DriveCommand::Paste(Some(text)),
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
        if self.watched() == Some((&session, &tab)) {
            return;
        }
        self.recording.stop();
        self.dismiss_address_suggestions(cx);
        self.stop_showing();
        self.sessions.waking = None;
        if let Some(host) = super::engine_host::backstaged(cx, &session) {
            self.watching = None;
            self.showing = Some(Showing::new(session, tab, banner, host, cx));
            cx.notify();
            return;
        }
        // A space no app hosts now, after the app or the service restarted:
        // shown once the service handed it to this app.
        if self.is_space(&session) {
            self.watching = None;
            if self.revive(&session, cx) {
                self.sessions.waking = Some((session, tab, banner));
            }
            cx.notify();
            return;
        }
        let slot = Arc::new(FrameSlot::default());
        let (stop, stopped) = oneshot::channel();
        let (drive, inputs) = mpsc::unbounded_channel();
        let start = WatchStart {
            session: session.clone(),
            tab: tab.clone(),
            slot: slot.clone(),
            stop: stopped,
            drive: inputs,
        };
        if self.send(start, cx) {
            self.watching = Some(Watching {
                personal: false,
                session,
                tab,
                banner,
                slot,
                frame: None,
                drive,
                driving: false,
                cursor: PageCursor::Arrow,
                _stop: stop,
            });
        }
    }

    /// Stops watching and shows the window's own tab again.
    pub fn stop_watching(&mut self, cx: &mut Context<Self>) {
        if self.watching.is_some() {
            self.recording.stop();
        }
        let waking = self.sessions.waking.take().is_some();
        if waking | self.watching.take().is_some() | self.stop_showing() {
            cx.notify();
        }
    }

    /// Shows the space's tab the person picked once this app hosts it.
    pub(super) fn show_woken(&mut self, cx: &mut Context<Self>) {
        if let Some((session, ..)) = &self.sessions.waking
            && super::engine_host::backstaged(cx, session).is_some()
            && let Some((session, tab, banner)) = self.sessions.waking.take()
        {
            self.watch_tab(session, tab, banner, cx);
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
        let groups = self.offered_groups(cx);
        groups
            .active
            .iter()
            .chain(&groups.settled)
            .find(|row| row.id == session && row.watchable.contains(&tab.0))
            .map(crate::sessions::watch_banner)
    }

    /// What the person is watching, as session id and tab.
    pub fn watched(&self) -> Option<(&str, &Tab)> {
        self.watching
            .as_ref()
            .map(|w| (w.session.as_str(), &w.tab))
            .or_else(|| self.showing.as_ref().map(|s| (s.session.as_str(), &s.tab)))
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
    pub fn own_page(&self) -> Option<&FrameTab> {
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
    pub(super) fn watch_update(&mut self, slot: &Arc<FrameSlot>, update: WatchUpdate) -> bool {
        let Some(watching) = self
            .watching
            .as_mut()
            .filter(|w| Arc::ptr_eq(&w.slot, slot))
        else {
            return false;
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
            WatchUpdate::Driving => watching.driving = true,
            WatchUpdate::Clicked => {}
            WatchUpdate::Dialog(took, message) => {
                watching.driving |= took;
                self.error = Some(message);
            }
            WatchUpdate::DriveFailed(message) => {
                watching.driving = watching.personal;
                watching.cursor = PageCursor::Arrow;
                self.watch_view.blur();
                popup::dismiss();
                self.error = Some(message);
            }
            WatchUpdate::Ended(message) => {
                self.recording.stop();
                self.watching = None;
                popup::dismiss();
                self.error = Some(message);
            }
        }
        true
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
    use super::*;

    fn input(input: DriveInput) -> DriveCommand {
        DriveCommand::Input(input)
    }

    fn moved(x: f64, pressed: bool) -> DriveInput {
        DriveInput::Move { x, y: 0.0, pressed }
    }

    #[test]
    fn commands_queued_behind_a_round_trip_fold_without_reordering_anything() {
        let (queue, mut queued) = mpsc::unbounded_channel();
        let wheel = |delta_y| DriveInput::Wheel {
            x: 1.0,
            y: 1.0,
            delta_x: 0.0,
            delta_y,
        };
        let up = DriveInput::Up {
            x: 4.0,
            y: 0.0,
            count: 1,
        };
        for command in [
            input(moved(2.0, true)),
            input(moved(3.0, true)),
            input(up.clone()),
            DriveCommand::Density(2.0),
            input(wheel(5.0)),
            input(wheel(7.0)),
            DriveCommand::Dismissed(3),
            input(wheel(1.0)),
            DriveCommand::HandBack,
        ] {
            queue.send(command).unwrap();
        }
        let batch = coalesce(input(moved(1.0, true)), &mut queued);
        assert_eq!(
            batch,
            [
                input(moved(3.0, true)),
                input(up),
                DriveCommand::Density(2.0),
                input(wheel(12.0)),
                // An input after a dismiss count stays after it.
                DriveCommand::Dismissed(3),
                input(wheel(1.0)),
                DriveCommand::HandBack,
            ]
        );
        assert!(queued.try_recv().is_err(), "the queue is drained");
    }

    #[test]
    fn a_window_resize_folds_to_its_last_size_and_keeps_its_place() {
        let (queue, mut queued) = mpsc::unbounded_channel();
        let view = |width| DriveCommand::View {
            size: [width, 700.0],
            scale: 2.0,
        };
        for command in [
            view(910.0),
            view(920.0),
            input(moved(1.0, false)),
            view(930.0),
        ] {
            queue.send(command).unwrap();
        }
        assert_eq!(
            coalesce(view(900.0), &mut queued),
            [view(920.0), input(moved(1.0, false)), view(930.0)]
        );
    }

    #[test]
    fn only_a_press_or_a_key_takes_a_tab_nobody_drives() {
        let wheel = DriveInput::Wheel {
            x: 0.0,
            y: 0.0,
            delta_x: 0.0,
            delta_y: 1.0,
        };
        for gesture in [moved(1.0, true), moved(1.0, false), wheel] {
            assert!(!takes_the_tab(&gesture), "{gesture:?}");
        }
        let up = DriveInput::Up {
            x: 0.0,
            y: 0.0,
            count: 1,
        };
        assert!(!takes_the_tab(&up));
        let down = DriveInput::Down {
            x: 0.0,
            y: 0.0,
            count: 1,
        };
        assert!(takes_the_tab(&down));
        assert!(takes_the_tab(&DriveInput::Key { key: "Tab".into() }));
    }
}
