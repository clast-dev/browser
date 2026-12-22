//! One loop for a tab a window shows and the person may drive (#525):
//! its frames go to the window, and the person's input goes to the page,
//! taking the tab from the agents, showing the popups and dialogs it
//! opens, and handing the tab back.
//!
//! The loop knows the tab only as [`Frames`] and [`Drive`], and the window
//! only as [`Window`]. [`sdk`] implements the first two for a tab of the
//! service; a browser that hosts its own tabs implements them itself.
//!
//! # One loop, separate drivers
//!
//! The state every tab needs is here: which input takes the tab, the
//! popup the person may pick from, when the display's density and the
//! page area reach the tab, and what a refused input means. Who has the
//! tab, and what stopping costs, is the driver's, because it differs:
//!
//! - A service tab is driven through an owner connection. The first press
//!   or key opens it, a failed input drops it, and closing it hands the
//!   tab back. Its window may drop [`run`] at any await: the connection
//!   closes with it and the service releases what was held.
//! - A tab the app hosts itself is the person's from the start and is
//!   never handed back, so its driver always reports [`Drive::driving`].
//!   Nothing releases a held button or an open composition for it, so its
//!   window stops [`run`] between inputs and settles the driver itself
//!   before it lets the frames go.

pub mod sdk;

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use clast_browser_sdk::{DriveInput, MAX_DRIVE_SCALE, Popup};
use tokio::sync::mpsc;

use crate::drive::{DensityPlan, OpenPopup};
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
    /// Copies the page's selection to the window's clipboard; `done` is
    /// set once it has, or has failed.
    Copy {
        cut: bool,
        done: CopyDone,
    },
    /// Pastes text the clipboard held when the person pasted, or, with
    /// `None` for a paste while a copy still ran, what the clipboard holds
    /// once the loop takes it: the copied text.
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
    HandBack,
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
    /// The window holds a frame to draw ([`Window::put_frame`]).
    Frame,
    /// The person's first input took the tab: the window offers Hand back.
    Driving,
    /// A later click landed in the page: its keys go there again.
    Clicked,
    /// The cursor the page shows under the pointer.
    Cursor(PageCursor),
    /// The person's press would have opened this popup in the page, where
    /// no frame shows it (#15): the window shows it, unless a dismissal
    /// came after the input it answers ([`Command::Dismissed`]).
    Popup(Popup, u64),
    /// The tab refused the person's input; it is not driven.
    DriveFailed(String),
    /// The input landed and opened a dialog the view cannot show; the tab
    /// stays driven. True when it was the input that took the tab.
    Dialog(bool, String),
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
}

/// Why an input did not go through.
#[derive(Debug, Clone, PartialEq)]
pub enum DriveError {
    /// The input landed and the page opened a dialog: the person keeps the
    /// tab. The notice is for the person; `None` when the window hears of
    /// the tab's dialogs another way.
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

/// The person's side of a tab: who has it, and their input to its page.
/// See the module on why that is the driver's and not the loop's.
pub trait Drive {
    /// Whether the person has the tab. Until then only a press or a key
    /// reaches [`Drive::send`], which takes it.
    fn driving(&self) -> bool;

    /// Sends `input` to the page, first taking the tab if nobody drives it
    /// through here yet.
    fn send(&mut self, input: DriveInput) -> impl Future<Output = Result<Sent, DriveError>> + Send;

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

    /// Gives the tab back to the agents.
    fn hand_back(&mut self) -> impl Future<Output = ()> + Send;

    /// An input failed: the tab is no longer the person's, unless it
    /// always is.
    fn hang_up(&mut self);
}

/// What the loop needs of the window showing the tab.
pub trait Window {
    /// Keeps `frame` as the newest to draw, in place of one not drawn yet;
    /// true when the window needs telling ([`Update::Frame`]).
    fn put_frame(&self, frame: Frame) -> bool;

    /// Tells the window; false once it is gone.
    fn update(&self, update: Update) -> impl Future<Output = bool> + Send;

    /// The clipboard's text, when it holds any.
    fn clipboard_text(&self) -> Option<String>;

    fn set_clipboard_text(&self, text: &str);
}

/// Shows the tab's frames in `window` and sends the person's `commands`
/// to its page, until the frames end (`Err` says why, for the person) or
/// the window is gone. The caller keeps `frames` and `driver`: a driver
/// that must settle what it held does so before it lets the frames go.
pub async fn run(
    frames: &mut impl Frames,
    driver: &mut impl Drive,
    window: &impl Window,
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
        if Control::default().run(driver, window, commands).await {
            std::future::pending::<()>().await;
        }
    };
    tokio::select! {
        ended = show => ended,
        () = drive => Ok(()),
    }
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

/// A popup and the dismissal count its input was sent under.
type Answered = (Popup, u64);

#[derive(Default)]
struct Control {
    density: DensityPlan,
    /// The page area the tab is still to be laid out for.
    view: Option<([f64; 2], f64)>,
    open_popup: OpenPopup,
    /// A popup a press answered, shown once its button is up: a menu shown
    /// under a held button would swallow the release.
    pressed_popup: Option<Answered>,
    dismissed: u64,
}

impl Control {
    /// True when the commands ended, false when the window is gone.
    async fn run(
        &mut self,
        driver: &mut impl Drive,
        window: &impl Window,
        commands: &mut mpsc::UnboundedReceiver<Command>,
    ) -> bool {
        loop {
            let first = tokio::select! {
                first = commands.recv() => match first {
                    Some(first) => first,
                    None => return true,
                },
                () = tokio::time::sleep(VIEW_RETRY), if self.view.is_some() => {
                    self.lay_out(driver).await;
                    continue;
                }
            };
            for command in coalesce(first, commands) {
                let (update, mut popup) = self.command(command, driver, window).await;
                // Handed back or failed: no popup of that drive is shown
                // or picked from.
                if !driver.driving() {
                    self.pressed_popup = None;
                    self.open_popup.close();
                    popup = None;
                }
                let popup = popup.map(|(popup, dismissed)| Update::Popup(popup, dismissed));
                for update in update.into_iter().chain(popup) {
                    if !window.update(update).await {
                        return false;
                    }
                }
            }
        }
    }

    async fn command(
        &mut self,
        command: Command,
        driver: &mut impl Drive,
        window: &impl Window,
    ) -> (Option<Update>, Option<Answered>) {
        // The clipboard is read and written here, in command order: a
        // paste after a copy pastes what it copied. Only while driving: a
        // copy or paste never takes the tab.
        let update = match command {
            Command::Input(input) => return self.input(input, driver).await,
            Command::Copy { cut, done } => {
                let copied = match driver.driving() {
                    true => driver.copy(cut).await,
                    false => Ok(String::new()),
                };
                let update = match copied {
                    // Nothing selected keeps the clipboard as it was.
                    Ok(text) if text.is_empty() => None,
                    Ok(text) => {
                        window.set_clipboard_text(&text);
                        None
                    }
                    Err(error) => refused(driver, error, false),
                };
                done.set();
                update
            }
            // Nothing to paste: as a browser does, nothing happens.
            Command::Paste(held) if driver.driving() => {
                match held.or_else(|| window.clipboard_text()) {
                    Some(text) => match driver.paste(text).await {
                        Ok(()) => None,
                        Err(error) => refused(driver, error, false),
                    },
                    None => None,
                }
            }
            Command::Paste(_) => None,
            Command::CancelComposition => {
                if driver.driving() {
                    driver.cancel_composition().await;
                }
                None
            }
            // Sent after the next gesture, so the press that follows lands
            // on the layout it was aimed at.
            Command::Density(scale) => {
                self.density.display(scale.clamp(1.0, MAX_DRIVE_SCALE));
                None
            }
            Command::View { size, scale } => {
                self.view = Some((size, scale.clamp(1.0, MAX_DRIVE_SCALE)));
                self.lay_out(driver).await;
                None
            }
            Command::Dismissed(count) => {
                self.dismissed = count;
                None
            }
            Command::HandBack => {
                driver.hand_back().await;
                None
            }
        };
        (update, None)
    }

    async fn input(
        &mut self,
        input: DriveInput,
        driver: &mut impl Drive,
    ) -> (Option<Update>, Option<Answered>) {
        let first = !driver.driving();
        // A hover of a tab nobody drives, or a pick for a popup this drive
        // no longer has open.
        if (first && !takes_the_tab(&input)) || !self.open_popup.admits(&input) {
            return (None, None);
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
        let sent = match driver.send(input.clone()).await {
            Ok(sent) => sent,
            // The popup closed meanwhile (another press, another page):
            // there is nothing to set.
            Err(DriveError::NotInteractable(_)) if pick => return (None, None),
            // No history that way: the tab stays with whoever has it.
            Err(DriveError::NavigationFailed(_))
                if matches!(input, DriveInput::Back | DriveInput::Forward) =>
            {
                if first {
                    driver.hang_up();
                }
                return (None, None);
            }
            Err(error) => return (refused(driver, error, first), None),
        };
        if let DriveInput::Move { pressed: false, .. } = input {
            let cursor = match sent {
                Sent::Cursor(cursor) => PageCursor::from_css(&cursor),
                _ => PageCursor::Arrow,
            };
            return (Some(Update::Cursor(cursor)), None);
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
        let popup = match input {
            DriveInput::Down { .. } => {
                self.pressed_popup = answered;
                None
            }
            DriveInput::Up { .. } => answered.or(self.pressed_popup.take()),
            _ => answered,
        };
        let update = match first {
            true => Some(Update::Driving),
            false => click.then_some(Update::Clicked),
        };
        (update, popup)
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
fn refused(driver: &mut impl Drive, error: DriveError, first: bool) -> Option<Update> {
    if let DriveError::Dialog(notice) = error {
        return notice.map(|notice| Update::Dialog(first, notice));
    }
    driver.hang_up();
    error.message().map(Update::DriveFailed)
}

#[cfg(test)]
mod tests;
