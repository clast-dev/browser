//! One loop for a tab a window shows and the person may drive (#525):
//! its frames go to the window, and the person's input goes to the page,
//! taking the tab from the agents, showing the popups and dialogs it
//! opens, and handing the tab back.
//!
//! The loop knows the tab only as [`Frames`] and [`Drive`], and the window
//! only as [`Screen`] and [`Window`]. [`sdk`] implements the first two for
//! a tab of the service; a browser that hosts its own tabs implements them
//! itself. A window that draws from one state, and not from every
//! [`Update`], keeps a [`State`].
//!
//! # One loop, separate drivers
//!
//! The state every tab needs is here: which input reaches the page, the
//! popup the person may pick from, when the display's density and the
//! page area reach the tab, and what a refused input means. Who has the
//! tab, and what stopping costs, is the driver's, because it differs:
//!
//! - [`sdk::Driver`] drives a service tab through an owner connection that
//!   is the hold on the tab. The first press or key opens it, a failed
//!   input drops it, and closing it hands the tab back.
//! - [`sdk::DialogDriver`] drives a service tab for a window that shows
//!   the tab's dialogs. Its connection reads them before the person takes
//!   the tab and after they gave it back, so the hold is not the
//!   connection: the person asks for the tab, and the service says whether
//!   they still have it.
//! - A tab the app hosts itself is the person's from the start and is
//!   never handed back, so its driver always reports [`Drive::driving`].
//!
//! A window may drop the loop of a service tab at any await: the
//! connection closes with it and the service releases what was held.
//! Nothing does that for a tab the app hosts, so its window stops [`run`]
//! between inputs and settles the driver itself before it lets the frames
//! go.

pub mod sdk;
mod state;

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use clast_browser_sdk::{DriveInput, MAX_DRIVE_SCALE, Popup, Press, WatchedDialogState};
use tokio::sync::mpsc;

pub use state::{State, Step};

use crate::drive::{DensityPlan, OpenPopup, passes_open_popup};
use crate::watched_input::{PageCursor, merge};

/// A frame to draw: the encoded image (PNG or JPEG), the viewport it
/// shows, in CSS pixels, and the tab's address, when the tab said.
#[derive(Debug, Clone)]
pub struct Frame {
    pub image: Arc<[u8]>,
    pub css_size: Option<[f64; 2]>,
    pub url: Option<String>,
}

/// What the window sends the loop for the person.
#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    Input(DriveInput),
    /// Input with another button than the left one, or with keys held.
    Press(DriveInput, Press),
    /// Takes the tab for the person, with no input to its page.
    TakeControl,
    HandBack,
    /// Answers the tab's dialog `id`, if it is still the one open.
    Answer {
        id: u64,
        accept: bool,
        text: Option<String>,
    },
    /// Sends the tab to another page, or stops that. `id` counts the
    /// window's loads, to tell which of them failed.
    Load {
        id: u64,
        input: DriveInput,
    },
    /// The window closed this popup ([`Window::holds_popups`]): input is
    /// the page's again.
    ClosePopup(u64),
    /// Copies the page's selection to the window's clipboard; `done` is
    /// set once it has, or has failed. `after_copy`: an earlier copy was
    /// still running when the person asked for this one.
    Copy {
        cut: bool,
        after_copy: bool,
        done: CopyDone,
    },
    /// Pastes `held`, the text the clipboard held when the person pasted.
    /// With `after_copy`, for a paste while a copy still ran, the copied
    /// text comes first ([`Window::paste_text`]).
    Paste {
        held: Option<String>,
        after_copy: bool,
    },
    /// Cancels the page's composition while the person still drives; never
    /// takes the tab, so a cancel after Hand back leaves it to the agents
    /// (the service cancels on hand back itself).
    CancelComposition,
    /// The pixels per point of the display showing the frame: the tab
    /// renders at it from the person's next press until the hand back, so
    /// the frames are sharp (#15).
    Density(f64),
    /// The page area showing the tab: its size in points and its display's
    /// pixels per point. A tab the app hosts itself is laid out for it
    /// (#397); an agent's keeps the viewport its agent works in.
    View {
        size: [f64; 2],
        scale: f64,
    },
    /// The window's count of popup dismissals as the inputs after it were
    /// sent: a popup one of them answers is shown only while no later
    /// dismissal (a press elsewhere) has come.
    Dismissed(u64),
    /// The window watches no more: the loop ends.
    Stop,
}

/// Set when a [`Command::Copy`] has finished with the clipboard.
#[derive(Debug, Clone, Default)]
pub struct CopyDone(Arc<AtomicBool>);

impl CopyDone {
    fn set(&self) {
        self.0.store(true, Ordering::Release);
    }

    pub fn get(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

impl PartialEq for CopyDone {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

/// What the loop tells the window.
#[derive(Debug, Clone, PartialEq)]
pub enum Update {
    /// The window holds a frame to draw ([`Screen::put_frame`]).
    Frame,
    /// The person took the tab, by their first input or by asking: the
    /// window offers Hand back.
    Driving,
    /// A later click landed in the page: its keys go there again.
    Clicked,
    /// The cursor the page shows under the pointer.
    Cursor(PageCursor),
    /// The person's press would have opened this popup in the page, where
    /// no frame shows it (#15): the window shows it, unless a dismissal
    /// came after the input it answers ([`Command::Dismissed`]).
    Popup(Popup, u64),
    /// The popup the window holds is no longer the page's
    /// ([`Window::holds_popups`]).
    PopupClosed,
    /// The tab refused the person's input; it is not driven.
    DriveFailed(String),
    /// The input landed and opened a dialog the view cannot show; the tab
    /// stays driven. True when it was the input that took the tab.
    Dialog(bool, String),
    /// What the service says of the tab ([`Drive::watched`]): its dialog,
    /// whether the person has it, and whether it loads.
    Watched(WatchedDialogState),
    /// The tab did not go where load `id` sent it, and why.
    LoadFailed(u64, String),
    /// The tab's service cannot take the input the person made
    /// ([`Sent::Unsupported`]).
    Unsupported,
    /// The watch ended: the tab closed, its session ended, or the service
    /// refused or went away.
    Ended(String),
}

/// The frames of the tab the window shows.
pub trait Frames {
    /// The next frame, or why there will be none: the tab closed, say.
    fn next(&mut self) -> impl Future<Output = Result<Frame, String>> + Send;
}

/// What an input did in the page.
#[derive(Debug, Clone, PartialEq)]
pub enum Sent {
    Done,
    /// The press would have opened this popup in the page.
    Popup(Popup),
    /// The CSS cursor of the page under a hover.
    Cursor(String),
    /// Not sent: the tab's service does not know this input.
    Unsupported,
}

/// Why an input did not go through.
#[derive(Debug, Clone, PartialEq)]
pub enum DriveError {
    /// A dialog is in the way: the input landed and the page opened it, or
    /// it was open already. The person keeps the tab. The notice is for
    /// the person; `None` when the window hears of the tab's dialogs
    /// another way.
    Dialog(Option<String>),
    /// What the input was for is gone: a popup that closed meanwhile.
    NotInteractable(String),
    /// The tab did not go where the input sent it: no history that way.
    NavigationFailed(String),
    Failed(String),
}

impl DriveError {
    fn message(self) -> Option<String> {
        match self {
            Self::Dialog(notice) => notice,
            Self::NotInteractable(message)
            | Self::NavigationFailed(message)
            | Self::Failed(message) => Some(message),
        }
    }
}

/// Whether the person's input reaches the page of a tab they drive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reach {
    Open,
    /// The tab waits for another page. The browser holds input to this
    /// one back until the server answers, and everything sent after it
    /// waits too. So the page gets none, which leaves a hand back, a stop
    /// and another address free to go out.
    Opening,
    /// A dialog is open over the page.
    Blocked,
}

/// The person's side of a tab: who has it, and their input to its page.
/// See the module on why that is the driver's and not the loop's.
pub trait Drive: Send {
    /// Whether the person has the tab.
    fn driving(&self) -> bool;

    /// Ends when the person lost the tab with no input to find out by, with
    /// why. The frames can come over another connection and go on.
    fn lost(&self) -> impl Future<Output = String> + Send {
        std::future::pending()
    }

    /// Whether a press or a key takes a tab nobody drives. Otherwise only
    /// [`Drive::take`] does, and input to such a tab goes nowhere.
    fn taken_by_input(&self) -> bool {
        true
    }

    /// Whether input reaches the page of the tab the person drives.
    fn reach(&self) -> Reach {
        Reach::Open
    }

    /// Takes the tab for the person, with no input to its page.
    fn take(&mut self) -> impl Future<Output = Result<(), DriveError>> + Send {
        async { Ok(()) }
    }

    /// Sends `input` to the page, first taking the tab if nobody drives it
    /// through here yet.
    fn send(&mut self, input: DriveInput) -> impl Future<Output = Result<Sent, DriveError>> + Send;

    /// [`Drive::send`] for a press with another button than the left one, or
    /// with keys held. A driver that does not tell the page of the keys
    /// presses plainly.
    fn send_press(
        &mut self,
        input: DriveInput,
        press: Press,
    ) -> impl Future<Output = Result<Sent, DriveError>> + Send {
        async move {
            match press.middle {
                true => Ok(Sent::Unsupported),
                false => self.send(input).await,
            }
        }
    }

    /// Sends the tab to another page, or stops that.
    fn load(&mut self, input: DriveInput) -> impl Future<Output = Result<(), DriveError>> + Send {
        async move { self.send(input).await.map(drop) }
    }

    /// The page's selection, removed from the page with `cut`. Only while
    /// driving, as are the three methods below.
    fn copy(&mut self, cut: bool) -> impl Future<Output = Result<String, DriveError>> + Send;

    fn paste(&mut self, text: String) -> impl Future<Output = Result<(), DriveError>> + Send;

    /// Ends the page's composition, if it has one. A failure surfaces on
    /// the next input.
    fn cancel_composition(&mut self) -> impl Future<Output = ()> + Send;

    /// Renders the tab at `scale` pixels per point; false when the tab
    /// refused (behind an alert, say), to be asked again after the next
    /// gesture. A tab laid out for its view ([`Drive::lay_out`]) has its
    /// density from there and nothing to do here.
    fn set_density(&mut self, scale: f64) -> impl Future<Output = bool> + Send {
        let _ = scale;
        async { true }
    }

    /// Lays the tab out for the page area showing it; false when it could
    /// not yet (under a held button, behind a dialog), to be asked again.
    /// An agent's tab keeps its viewport and has nothing to do here.
    fn lay_out(&mut self, size: [f64; 2], scale: f64) -> impl Future<Output = bool> + Send {
        let _ = (size, scale);
        async { true }
    }

    /// Whether the loop asks [`Drive::watched`] every [`DIALOG_POLL`]: a
    /// dialog a timer opens, or an agent answers, comes with no input.
    fn polls(&self) -> bool {
        false
    }

    /// What the service says of the tab now, for a window that shows its
    /// dialogs; `None` from a driver that does not ask. `poll` when the
    /// loop asks on its own and not after the person's command.
    fn watched(
        &mut self,
        poll: bool,
    ) -> impl Future<Output = Result<Option<WatchedDialogState>, DriveError>> + Send {
        let _ = poll;
        async { Ok(None) }
    }

    /// Answers the tab's dialog `id`, if the person may and it is still
    /// the one open, and says what the tab shows then.
    fn answer(
        &mut self,
        id: u64,
        accept: bool,
        text: Option<String>,
    ) -> impl Future<Output = Result<Option<WatchedDialogState>, DriveError>> + Send {
        let _ = (id, accept, text);
        async { Ok(None) }
    }

    /// Gives the tab back to the agents.
    fn hand_back(&mut self) -> impl Future<Output = Result<(), DriveError>> + Send;

    /// An input failed: the tab is no longer the person's, unless it
    /// always is.
    fn hang_up(&mut self);
}

/// Where the window keeps the frame it draws next.
pub trait Screen {
    /// Keeps `frame` as the newest to draw, in place of one not drawn yet;
    /// true when the window needs telling ([`Update::Frame`]).
    fn put_frame(&self, frame: Frame) -> bool;
}

/// What the loop needs of the window showing the tab.
pub trait Window {
    /// Tells the window; false once it is gone.
    fn update(&self, update: Update) -> impl Future<Output = bool> + Send;

    /// A [`Command::Copy`] is through with `text`, the page's selection:
    /// empty when nothing was selected or the copy did not happen, which
    /// keeps the clipboard as it was.
    fn copied(&self, text: &str, after_copy: bool);

    /// The text a [`Command::Paste`] pastes, if any.
    fn paste_text(&self, held: Option<String>, after_copy: bool) -> Option<String>;

    /// Whether the window shows a popup in the page area until it is
    /// closed there ([`Command::ClosePopup`], [`Update::PopupClosed`]).
    /// Meanwhile only presses and picks reach the page: keys, text, moves
    /// and scrolls queued before the window showed the popup were not
    /// meant for the page.
    fn holds_popups(&self) -> bool {
        false
    }

    /// The browser answered load `id` ([`Command::Load`]), or it was not
    /// sent. What the tab shows since is in the step's [`Update`]s.
    fn load_answered(&self, id: u64) {
        let _ = id;
    }

    /// A step of the loop is through, with every [`Update`] it had; a
    /// window that draws from one [`State`] publishes it now.
    fn settled(&self, step: Step, driving: bool) {
        let _ = (step, driving);
    }
}

/// Shows the tab's frames in `window` and sends the person's `commands`
/// to its page, until the frames end (`Err` says why, for the person) or
/// the window is gone. The caller keeps `frames` and `driver`: a driver
/// that must settle what it held does so before it lets the frames go.
pub async fn run(
    frames: &mut impl Frames,
    driver: &mut impl Drive,
    window: &(impl Window + Screen),
    commands: &mut mpsc::UnboundedReceiver<Command>,
) -> Result<(), String> {
    let show = async {
        loop {
            let frame = frames.next().await?;
            if window.put_frame(frame) && !window.update(Update::Frame).await {
                return Ok(());
            }
        }
    };
    let drive = async {
        // No more input: the watch goes on.
        if drive(driver, window, commands).await {
            std::future::pending::<()>().await;
        }
    };
    tokio::select! {
        ended = show => ended,
        () = drive => Ok(()),
    }
}

/// Sends the person's `commands` to the tab's page: [`run`] without the
/// frames, for a window that reads them elsewhere. True when the commands
/// ended, false when the window is gone or stopped watching.
pub async fn drive(
    driver: &mut impl Drive,
    window: &impl Window,
    commands: &mut mpsc::UnboundedReceiver<Command>,
) -> bool {
    Control::default().run(driver, window, commands).await
}

/// Folds the commands queued behind the first into as few as it can:
/// pointer moves and wheel deltas that piled up while a round trip ran
/// cost one more, so a drag or a fling never lags behind the hand.
fn coalesce(first: Command, queued: &mut mpsc::UnboundedReceiver<Command>) -> Vec<Command> {
    let mut batch = vec![first];
    while let Ok(next) = queued.try_recv() {
        let next = match (batch.last_mut(), next) {
            // Only the newest size of a window being resized counts.
            (Some(last @ Command::View { .. }), next @ Command::View { .. }) => {
                *last = next;
                continue;
            }
            (Some(Command::Input(last)), Command::Input(next)) => match merge(last, next) {
                Some(next) => Command::Input(next),
                None => continue,
            },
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

/// How soon a page area the tab did not take (behind a dialog, say) is
/// sent again.
const VIEW_RETRY: Duration = Duration::from_millis(250);

/// How often a driver that [`Drive::polls`] is asked what its tab shows.
pub const DIALOG_POLL: Duration = Duration::from_millis(150);

/// A popup and the dismissal count its input was sent under.
type Answered = (Popup, u64);

#[derive(Default)]
struct Control {
    density: DensityPlan,
    /// The page area the tab is still to be laid out for.
    view: Option<([f64; 2], f64)>,
    open_popup: OpenPopup,
    /// A popup a press answered, shown once its button is up: a menu shown
    /// under a held button would swallow the release. Until then it holds
    /// back no input: the release may never come.
    pressed_popup: Option<Answered>,
    /// The popup a window that holds popups shows.
    shown: Option<u64>,
    /// A release that came while the tab waited for another page. Sent
    /// then, it would wait behind the load, and so would a stop and a
    /// hand back.
    owed_release: Option<Command>,
    dismissed: u64,
}

impl Control {
    /// True when the commands ended, false when the window is gone or
    /// stopped watching.
    async fn run(
        &mut self,
        driver: &mut impl Drive,
        window: &impl Window,
        commands: &mut mpsc::UnboundedReceiver<Command>,
    ) -> bool {
        let mut poll = tokio::time::interval(DIALOG_POLL);
        poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            // `None` is a poll.
            let first = tokio::select! {
                biased;
                _ = poll.tick(), if driver.polls() => None,
                first = commands.recv() => match first {
                    Some(first) => Some(first),
                    None => return true,
                },
                () = tokio::time::sleep(VIEW_RETRY), if self.view.is_some() => {
                    self.lay_out(driver).await;
                    continue;
                }
                message = driver.lost() => {
                    driver.hang_up();
                    // The poll puts away what the drive left in the window.
                    if !window.update(Update::DriveFailed(message)).await
                        || !self.step(None, driver, window).await
                    {
                        return false;
                    }
                    continue;
                }
            };
            let mut batch = Vec::new();
            if driver.reach() != Reach::Opening
                && let Some(release) = self.owed_release.take()
            {
                batch.push(Some(release));
            }
            match first {
                Some(first) => batch.extend(coalesce(first, commands).into_iter().map(Some)),
                // A poll that took longer than its interval is due again at
                // once and wins the biased select: what the person sent
                // meanwhile runs after it, never behind the next poll.
                None => {
                    batch.push(None);
                    if let Ok(next) = commands.try_recv() {
                        batch.extend(coalesce(next, commands).into_iter().map(Some));
                    }
                }
            }
            for command in batch {
                if command == Some(Command::Stop) || !self.step(command, driver, window).await {
                    return false;
                }
            }
        }
    }

    /// One command, or a poll; false when the window is gone.
    async fn step(
        &mut self,
        command: Option<Command>,
        driver: &mut impl Drive,
        window: &impl Window,
    ) -> bool {
        let step = match command {
            None => Step::Poll,
            Some(Command::TakeControl | Command::HandBack | Command::Answer { .. }) => Step::Asked,
            Some(_) => Step::Other,
        };
        let load = match &command {
            Some(Command::Load { id, .. }) => Some(*id),
            _ => None,
        };
        let mut updates = Vec::new();
        let mut popup = match command {
            Some(command) => self.command(command, driver, window, &mut updates).await,
            None => {
                match driver.watched(true).await {
                    Ok(watched) => updates.extend(watched.map(Update::Watched)),
                    Err(error) => refused(driver, error, false, &mut updates).await,
                }
                None
            }
        };
        // Handed back or failed: no popup of that drive is shown or
        // picked from, and its hand back released a button still down.
        if !driver.driving() {
            self.pressed_popup = None;
            self.owed_release = None;
        }
        // Nor is one a dialog covers.
        if !driver.driving() || driver.reach() == Reach::Blocked {
            self.open_popup.close();
            popup = None;
        }
        if self
            .shown
            .is_some_and(|shown| self.open_popup.id() != Some(shown))
        {
            self.shown = None;
            updates.push(Update::PopupClosed);
        }
        if let Some((popup, dismissed)) = popup {
            if !window.holds_popups() {
                updates.push(Update::Popup(popup, dismissed));
            } else if self.open_popup.id() == Some(popup.id()) {
                self.shown = Some(popup.id());
                updates.push(Update::Popup(popup, dismissed));
            }
        }
        for update in updates {
            if !window.update(update).await {
                return false;
            }
        }
        if let Some(id) = load {
            window.load_answered(id);
        }
        window.settled(step, driver.driving());
        true
    }

    /// Whether a copy or a paste reaches the page. Neither takes the tab.
    fn reaches_page(&self, driver: &impl Drive) -> bool {
        driver.driving() && driver.reach() == Reach::Open && self.shown.is_none()
    }

    async fn command(
        &mut self,
        command: Command,
        driver: &mut impl Drive,
        window: &impl Window,
        updates: &mut Vec<Update>,
    ) -> Option<Answered> {
        match command {
            Command::Input(input) => {
                let plain = Press::default();
                return self.input(input, plain, driver, updates).await;
            }
            Command::Press(input, press) => {
                return self.input(input, press, driver, updates).await;
            }
            Command::TakeControl => {
                if !driver.driving() {
                    if let Err(error) = driver.take().await {
                        refused(driver, error, false, updates).await;
                        return None;
                    }
                    self.density.new_driver();
                    updates.push(Update::Driving);
                }
                reread(driver, updates).await;
            }
            Command::HandBack => match driver.hand_back().await {
                Ok(()) => reread(driver, updates).await,
                Err(error) => refused(driver, error, false, updates).await,
            },
            Command::Answer { id, accept, text } => match driver.answer(id, accept, text).await {
                Ok(watched) => updates.extend(watched.map(Update::Watched)),
                Err(error) => refused(driver, error, false, updates).await,
            },
            Command::Load { id, input } => {
                // A popup the window has not shown yet goes too.
                self.open_popup.close();
                self.pressed_popup = None;
                if driver.driving() && driver.reach() != Reach::Blocked {
                    match driver.load(input).await {
                        Ok(()) => {}
                        Err(DriveError::NavigationFailed(why)) => {
                            updates.push(Update::LoadFailed(id, why));
                        }
                        Err(error) => {
                            refused(driver, error, false, updates).await;
                            return None;
                        }
                    }
                }
                reread(driver, updates).await;
            }
            Command::ClosePopup(id) => {
                if self.open_popup.id() == Some(id) {
                    self.open_popup.close();
                }
            }
            // The clipboard is read and written here, in command order: a
            // paste after a copy pastes what it copied.
            Command::Copy {
                cut,
                after_copy,
                done,
            } => {
                let copied = match self.reaches_page(driver) {
                    true => driver.copy(cut).await,
                    false => Ok(String::new()),
                };
                window.copied(copied.as_deref().unwrap_or_default(), after_copy);
                if let Err(error) = copied {
                    refused(driver, error, false, updates).await;
                }
                done.set();
            }
            Command::Paste { held, after_copy } => {
                // Nothing to paste: as a browser does, nothing happens.
                if self.reaches_page(driver)
                    && let Some(text) = window.paste_text(held, after_copy)
                    && let Err(error) = driver.paste(text).await
                {
                    refused(driver, error, false, updates).await;
                }
            }
            Command::CancelComposition => {
                if driver.driving() {
                    driver.cancel_composition().await;
                }
            }
            // Sent after the next gesture, so the press that follows lands
            // on the layout it was aimed at.
            Command::Density(scale) => self.density.display(scale.clamp(1.0, MAX_DRIVE_SCALE)),
            Command::View { size, scale } => {
                self.view = Some((size, scale.clamp(1.0, MAX_DRIVE_SCALE)));
                self.lay_out(driver).await;
            }
            Command::Dismissed(count) => self.dismissed = count,
            Command::Stop => {}
        }
        None
    }

    async fn input(
        &mut self,
        input: DriveInput,
        press: Press,
        driver: &mut impl Drive,
        updates: &mut Vec<Update>,
    ) -> Option<Answered> {
        let first = !driver.driving();
        if !first && driver.reach() == Reach::Opening && matches!(input, DriveInput::Up { .. }) {
            self.owed_release = Some(match press.is_plain() {
                true => Command::Input(input),
                false => Command::Press(input, press),
            });
            return None;
        }
        // A hover of a tab nobody drives, or input to a page that takes
        // none now.
        let reaches = match first {
            true => driver.taken_by_input() && takes_the_tab(&input),
            false => driver.reach() == Reach::Open,
        };
        // A pick for a popup this drive no longer has open, or input
        // queued before the window showed the one that is.
        let admitted =
            self.open_popup.admits(&input) && (self.shown.is_none() || passes_open_popup(&input));
        if !reaches || !admitted {
            return None;
        }
        if first {
            self.density.new_driver();
        }
        let pick = matches!(input, DriveInput::Choose { .. } | DriveInput::Color { .. });
        let click = matches!(input, DriveInput::Click { .. } | DriveInput::Down { .. });
        self.open_popup.sending(&input);
        if click {
            self.pressed_popup = None;
        }
        let sent = match press.is_plain() {
            true => driver.send(input.clone()).await,
            false => driver.send_press(input.clone(), press).await,
        };
        let sent = match sent {
            Ok(Sent::Unsupported) => {
                updates.push(Update::Unsupported);
                return None;
            }
            Ok(sent) => sent,
            // The popup closed meanwhile (another press, another page):
            // there is nothing to set.
            Err(DriveError::NotInteractable(_)) if pick => return None,
            // No history that way: the tab stays with whoever has it.
            Err(DriveError::NavigationFailed(_))
                if matches!(input, DriveInput::Back | DriveInput::Forward) =>
            {
                if first {
                    driver.hang_up();
                }
                return None;
            }
            Err(error) => {
                refused(driver, error, first, updates).await;
                return None;
            }
        };
        if let DriveInput::Move { pressed: false, .. } = input {
            let cursor = match sent {
                Sent::Cursor(cursor) => PageCursor::from_css(&cursor),
                _ => PageCursor::Arrow,
            };
            updates.push(Update::Cursor(cursor));
            return None;
        }
        if !pick {
            self.density.sent(&input);
            // After the first gesture, so it lands on the layout it was
            // aimed at. Refused, it stays due for the next gesture.
            if let Some(scale) = self.density.due()
                && driver.set_density(scale).await
            {
                self.density.applied(scale);
            }
        }
        self.lay_out(driver).await;
        let answered = match sent {
            Sent::Popup(popup) => {
                self.open_popup.answered(&popup);
                Some((popup, self.dismissed))
            }
            _ => None,
        };
        updates.extend(match first {
            true => Some(Update::Driving),
            false => click.then_some(Update::Clicked),
        });
        match input {
            DriveInput::Down { .. } => {
                self.pressed_popup = answered;
                None
            }
            DriveInput::Up { .. } => answered.or(self.pressed_popup.take()),
            _ => answered,
        }
    }

    /// Lays the tab out for the page area last reported, if it is not yet.
    async fn lay_out(&mut self, driver: &mut impl Drive) {
        if let Some((size, scale)) = self.view
            && driver.lay_out(size, scale).await
        {
            self.view = None;
        }
    }
}

/// What a refused input tells the person. `first` when it was to take the
/// tab.
async fn refused(
    driver: &mut impl Drive,
    error: DriveError,
    first: bool,
    updates: &mut Vec<Update>,
) {
    if let DriveError::Dialog(notice) = error {
        updates.extend(notice.map(|notice| Update::Dialog(first, notice)));
        return reread(driver, updates).await;
    }
    driver.hang_up();
    updates.extend(error.message().map(Update::DriveFailed));
}

/// Asks what the tab shows after a command that may have changed it.
async fn reread(driver: &mut impl Drive, updates: &mut Vec<Update>) {
    match driver.watched(false).await {
        Ok(watched) => updates.extend(watched.map(Update::Watched)),
        Err(error) => {
            driver.hang_up();
            updates.extend(error.message().map(Update::DriveFailed));
        }
    }
}

#[cfg(test)]
mod tests;
