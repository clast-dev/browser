//! Watching a headless agent tab live (#9): the service streams the tab's
//! viewport and the page area shows the newest frame, scaled to fit, in
//! place of the window's own tab. A frame the shell has not drawn yet is
//! replaced by a newer one, never queued behind it.
//!
//! Driving it (#10): a click, scroll or key in the frame goes to the page
//! at the point it shows. The first takes the tab from the agents; the
//! banner's Hand back, or the watch ending, gives it back.

use std::cell::RefCell;
use std::ptr::NonNull;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use block2::RcBlock;
use clast_browser_sdk::{Client, DriveInput, Endpoint, ErrorCode, Tab};
use gpui::{Bounds, Context, Pixels, Window};
use objc2::{MainThreadMarker, rc::Retained, runtime::AnyObject};
use objc2_app_kit::{
    NSEvent, NSEventMask, NSEventModifierFlags, NSEventType, NSImage, NSImageScaling, NSImageView,
    NSResponder, NSWindowOrderingMode,
};
use objc2_foundation::NSData;
use tokio::sync::{mpsc, oneshot};

use super::page_slot::{self, FILL};
use super::{Command, Shell, Update};
use crate::drive::{ViewEvent, ViewFocus, page_point};

/// A frame to draw: the encoded image (PNG or JPEG) and the viewport it
/// shows, in CSS pixels, when the service said.
#[derive(Clone)]
pub(super) struct Frame {
    pub(super) image: Arc<[u8]>,
    pub(super) css_size: Option<[f64; 2]>,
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
#[derive(Debug, PartialEq)]
pub(super) enum DriveCommand {
    Input(DriveInput),
    HandBack,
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
                while let Some(command) = drive.recv().await {
                    let update = match command {
                        DriveCommand::Input(input) => {
                            let first = driver.is_none();
                            let sent = async {
                                if driver.is_none() {
                                    driver = Some(endpoint.driver().await?);
                                }
                                let driver = driver.as_mut().expect("connected above");
                                driver.drive(&session, &tab, input).await
                            };
                            match sent.await {
                                Ok(()) => first.then_some(WatchUpdate::Driving),
                                // The input landed and the page opened a
                                // dialog: the person keeps the tab.
                                Err(clast_browser_sdk::Error::DialogOpened(dialog)) => {
                                    Some(WatchUpdate::Dialog(first, dialog_notice(dialog.kind)))
                                }
                                Err(error) => {
                                    driver = None;
                                    Some(WatchUpdate::DriveFailed(drive_failed(&error)))
                                }
                            }
                        }
                        DriveCommand::HandBack => {
                            if let Some(mut driver) = driver.take() {
                                let _ = driver.drive_end(&session, &tab).await;
                            }
                            None
                        }
                    };
                    if let Some(update) = update
                        && updates
                            .send(Update::Watch(slot.clone(), update))
                            .await
                            .is_err()
                    {
                        return;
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

fn drive_failed(error: &clast_browser_sdk::Error) -> String {
    match error.code() {
        Some(ErrorCode::UnderHumanControl) => "Someone else controls this tab.".into(),
        Some(ErrorCode::Unsupported) => "This tab's browser cannot be driven from here.".into(),
        _ => format!("Your input did not reach the tab: {error}"),
    }
}

/// What the person is watching.
pub(super) struct Watching {
    pub(super) session: String,
    pub(super) tab: Tab,
    pub(super) banner: String,
    pub(super) slot: Arc<FrameSlot>,
    frame: Option<Frame>,
    /// To the stream, for the person's input ([`WatchStart::drive`]).
    drive: mpsc::UnboundedSender<DriveCommand>,
    /// The person's input took the tab, and it is not handed back.
    pub(super) driving: bool,
    /// Dropping it stops the stream ([`WatchStart::stop`]).
    _stop: oneshot::Sender<()>,
}

/// The frame, drawn by AppKit over the page area: a GPUI image would keep
/// every frame in its image cache. While it shows, an event monitor turns
/// the person's clicks, scrolls and keys in it into drive input.
#[derive(Default)]
pub(super) struct WatchView(Option<Shown>);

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
    /// The window's first responder when the keys went to the page: keys
    /// stay with the window once AppKit moves it.
    responder: Option<Retained<NSResponder>>,
}

impl Target {
    /// The page point under the event, when it lands on the drawn frame.
    fn page_point(&self, event: &NSEvent) -> Option<[f64; 2]> {
        let at = self
            .view
            .convertPoint_fromView(event.locationInWindow(), None);
        let bounds = self.view.bounds();
        let x = at.x - bounds.origin.x;
        let y = match self.view.isFlipped() {
            true => at.y - bounds.origin.y,
            false => bounds.origin.y + bounds.size.height - at.y,
        };
        let view = [bounds.size.width, bounds.size.height];
        page_point([x, y], view, self.css_size?)
    }

    /// The drive input `event` is, or `None` when the window keeps it.
    fn input(&mut self, event: &NSEvent) -> Option<DriveInput> {
        let responder = self.view.window().and_then(|w| w.firstResponder());
        let text;
        let event = match event.r#type() {
            NSEventType::KeyDown => {
                let ptr = |r: &Option<Retained<NSResponder>>| r.as_ref().map(Retained::as_ptr);
                if ptr(&self.responder) != ptr(&responder) {
                    self.focus.keys = false;
                }
                let held = NSEventModifierFlags::Command | NSEventModifierFlags::Control;
                text = event
                    .characters()
                    .map(|s| s.to_string())
                    .unwrap_or_default();
                ViewEvent::Key {
                    code: event.keyCode(),
                    text: &text,
                    shortcut: event.modifierFlags().intersects(held),
                }
            }
            NSEventType::ScrollWheel => ViewEvent::Scroll {
                at: self.page_point(event),
                delta: [event.scrollingDeltaX(), event.scrollingDeltaY()],
                precise: event.hasPreciseScrollingDeltas(),
            },
            _ => {
                self.responder = responder;
                ViewEvent::MouseDown {
                    at: self.page_point(event),
                    clicks: event.clickCount(),
                }
            }
        };
        self.focus.input(event)
    }

    /// Sends the input `event` is; true when the window must not see it.
    fn handle(&mut self, event: &NSEvent) -> bool {
        let ours = self.view.window().map(|w| w.windowNumber()) == Some(event.windowNumber());
        if !ours {
            return false;
        }
        match (self.input(event), &self.drive) {
            (Some(input), Some(drive)) => drive.send(DriveCommand::Input(input)).is_ok(),
            _ => false,
        }
    }
}

/// An AppKit local monitor: it sees only this app's events, and of those
/// only the ones `target`'s window gets; it never posts any.
struct InputMonitor(Retained<AnyObject>);

impl InputMonitor {
    fn new(target: Rc<RefCell<Target>>) -> Option<Self> {
        let handler = RcBlock::new(move |event: NonNull<NSEvent>| {
            // SAFETY: AppKit lends the event for the duration of this callback.
            let event_ref = unsafe { event.as_ref() };
            if target.borrow_mut().handle(event_ref) {
                std::ptr::null_mut()
            } else {
                event.as_ptr()
            }
        });
        let mask = NSEventMask::LeftMouseDown | NSEventMask::ScrollWheel | NSEventMask::KeyDown;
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
        if let Some(shown) = &self.0 {
            let mut target = shown.target.borrow_mut();
            target.css_size = frame.css_size;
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
        let shown = match self.0.take() {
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
                    focus: ViewFocus {
                        keys: false,
                        driving,
                    },
                    responder: None,
                }));
                let Some(monitor) = InputMonitor::new(target.clone()) else {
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
        self.0 = Some(Shown {
            image: frame.image.clone(),
            ..shown
        });
    }

    /// Keys stay with the window until the person clicks the frame again.
    pub(super) fn blur(&mut self) {
        if let Some(shown) = &self.0 {
            shown.target.borrow_mut().focus.keys = false;
        }
    }

    pub(super) fn clear(&mut self) {
        if let Some(shown) = self.0.take() {
            shown.target.borrow().view.removeFromSuperview();
        }
    }
}

impl Shell {
    /// Shows `tab` of the headless session `session` live in the page area.
    pub fn watch_tab(&mut self, session: String, tab: Tab, banner: String, cx: &mut Context<Self>) {
        if self
            .watching
            .as_ref()
            .is_some_and(|w| w.session == session && w.tab == tab)
        {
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
                session,
                tab,
                banner,
                slot,
                frame: None,
                drive,
                driving: false,
                _stop: stop,
            });
        }
    }

    /// Stops watching and shows the window's own tab again.
    pub fn stop_watching(&mut self, cx: &mut Context<Self>) {
        if self.watching.take().is_some() {
            cx.notify();
        }
    }

    /// Gives the driven tab back to the agents; the watch goes on at the
    /// watch rate.
    pub fn hand_back_watched(&mut self, cx: &mut Context<Self>) {
        let Some(watching) = self.watching.as_mut().filter(|w| w.driving) else {
            return;
        };
        watching.driving = false;
        let _ = watching.drive.send(DriveCommand::HandBack);
        self.watch_view.blur();
        cx.notify();
    }

    /// The banner for watching `tab` of `session`, when the sessions
    /// section offers that tab.
    pub fn watch_offer(&self, session: &str, tab: &Tab) -> Option<String> {
        let groups = self.session_groups();
        groups
            .active
            .iter()
            .find(|row| row.id == session && row.watchable.contains(&tab.0))
            .map(crate::sessions::watch_banner)
    }

    /// What the person is watching, as session id and tab.
    pub fn watched(&self) -> Option<(&str, &Tab)> {
        self.watching.as_ref().map(|w| (w.session.as_str(), &w.tab))
    }

    /// Whether the person drives the watched tab.
    pub fn driving(&self) -> bool {
        self.watching.as_ref().is_some_and(|w| w.driving)
    }

    pub(super) fn watch_update(&mut self, slot: &Arc<FrameSlot>, update: WatchUpdate) {
        let Some(watching) = self
            .watching
            .as_mut()
            .filter(|w| Arc::ptr_eq(&w.slot, slot))
        else {
            return;
        };
        match update {
            WatchUpdate::Frame => {
                if let Some(frame) = slot.take() {
                    watching.frame = Some(frame);
                }
            }
            WatchUpdate::Driving => watching.driving = true,
            WatchUpdate::Dialog(took, message) => {
                watching.driving |= took;
                self.error = Some(message);
            }
            WatchUpdate::DriveFailed(message) => {
                watching.driving = false;
                self.watch_view.blur();
                self.error = Some(message);
            }
            WatchUpdate::Ended(message) => {
                self.watching = None;
                self.error = Some(message);
            }
        }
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
