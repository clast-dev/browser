use std::collections::VecDeque;
use std::sync::Mutex;

use clast_browser_sdk::{Bounds, Dialog, DialogKind, Untrusted, WatchedDialog};

use super::*;

fn input(input: DriveInput) -> Command {
    Command::Input(input)
}

fn moved(x: f64, pressed: bool) -> DriveInput {
    DriveInput::Move { x, y: 0.0, pressed }
}

fn down() -> DriveInput {
    DriveInput::Down {
        x: 1.0,
        y: 1.0,
        count: 1,
    }
}

fn up() -> DriveInput {
    DriveInput::Up {
        x: 1.0,
        y: 1.0,
        count: 1,
    }
}

fn key(key: &str) -> DriveInput {
    DriveInput::Key { key: key.into() }
}

fn color(id: u64) -> Popup {
    Popup::Color {
        id,
        bounds: Bounds {
            x: 0.0,
            y: 0.0,
            width: 10.0,
            height: 10.0,
        },
        value: "#000000".into(),
    }
}

fn paste_after_copy() -> Command {
    Command::Paste {
        held: None,
        after_copy: true,
    }
}

fn pick(popup: u64) -> DriveInput {
    DriveInput::Color {
        popup,
        value: "#ffffff".into(),
    }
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
        Command::Density(2.0),
        input(wheel(5.0)),
        input(wheel(7.0)),
        Command::Dismissed(3),
        input(wheel(1.0)),
        Command::HandBack,
    ] {
        queue.send(command).unwrap();
    }
    let batch = coalesce(input(moved(1.0, true)), &mut queued);
    assert_eq!(
        batch,
        [
            input(moved(3.0, true)),
            input(up),
            Command::Density(2.0),
            input(wheel(12.0)),
            // An input after a dismiss count stays after it.
            Command::Dismissed(3),
            input(wheel(1.0)),
            Command::HandBack,
        ]
    );
    assert!(queued.try_recv().is_err(), "the queue is drained");
}

#[test]
fn a_window_resize_folds_to_its_last_size_and_keeps_its_place() {
    let (queue, mut queued) = mpsc::unbounded_channel();
    let view = |width| Command::View {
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

/// What the loop asked of the tab.
#[derive(Debug, PartialEq)]
enum Call {
    Take,
    Send(DriveInput),
    Load(DriveInput),
    Copy(bool),
    Paste(String),
    CancelComposition,
    Density(f64),
    LayOut([f64; 2], f64),
    Watched { poll: bool },
    Answer(u64, bool),
    HandBack,
    HangUp,
}

/// A tab that answers each input from a script, and `Sent::Done` once the
/// script is through.
#[derive(Default)]
struct FakeTab {
    /// The person's own: driven from the start, whatever happens.
    own: bool,
    /// Taken only when the person asks, and it says what it shows: as a
    /// window that shows the tab's dialogs drives it.
    asked: bool,
    polls: bool,
    /// How long each poll takes.
    poll_takes: Duration,
    connected: bool,
    calls: Vec<Call>,
    /// The keys and buttons told with its input.
    presses: Vec<Press>,
    answers: VecDeque<Result<Sent, DriveError>>,
    selection: String,
    /// How many times the tab refuses its layout.
    refuses_layout: usize,
    /// The dialog open over the page, and the one the driver knows of.
    dialog: Option<u64>,
    seen: Option<u64>,
    /// The tab waits for another page.
    opening: bool,
    /// Its connection ends a while after the person took it.
    loses: bool,
}

impl FakeTab {
    fn answering(answers: impl IntoIterator<Item = Result<Sent, DriveError>>) -> Self {
        Self {
            answers: answers.into_iter().collect(),
            ..Self::default()
        }
    }

    /// A tab of the kind `asked` says, answering from the script once the
    /// person has it ([`take`]).
    fn of(asked: bool, answers: impl IntoIterator<Item = Result<Sent, DriveError>>) -> Self {
        let mut tab = Self::answering(answers);
        tab.asked = asked;
        // The key or the call that takes it.
        tab.answers.push_front(Ok(Sent::Done));
        tab
    }

    fn sent(&self) -> Vec<&DriveInput> {
        self.calls
            .iter()
            .filter_map(|call| match call {
                Call::Send(input) => Some(input),
                _ => None,
            })
            .collect()
    }

    /// The calls after the tab was taken, without the questions a window
    /// that shows dialogs asks after its commands.
    fn calls_since_taken(&self) -> Vec<&Call> {
        let asks = |call: &&Call| matches!(call, Call::Watched { .. });
        self.calls
            .iter()
            .skip(1)
            .filter(|call| !asks(call))
            .collect()
    }

    fn shows(&mut self) -> WatchedDialogState {
        self.seen = self.dialog;
        let dialog = self.dialog.map(|id| WatchedDialog {
            id,
            dialog: Dialog {
                kind: DialogKind::Confirm,
                message: Untrusted {
                    origin: "https://example.com".into(),
                    nonce: "n".into(),
                    text: "Leave?".into(),
                },
                default_prompt: None,
            },
        });
        WatchedDialogState {
            dialog,
            driving: self.connected,
            right_click: true,
            middle_click: false,
            opening: self.opening,
            loading: self.opening,
        }
    }
}

/// What takes a tab of the kind `asked` says.
fn take(asked: bool) -> Command {
    match asked {
        true => Command::TakeControl,
        false => input(key("a")),
    }
}

impl Drive for FakeTab {
    fn driving(&self) -> bool {
        self.own || self.connected
    }

    async fn lost(&self) -> String {
        if !self.loses || !self.connected {
            return std::future::pending().await;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
        "lost".into()
    }

    fn taken_by_input(&self) -> bool {
        !self.asked
    }

    fn reach(&self) -> Reach {
        match (self.seen, self.opening) {
            (Some(_), _) => Reach::Blocked,
            (None, true) => Reach::Opening,
            (None, false) => Reach::Open,
        }
    }

    async fn take(&mut self) -> Result<(), DriveError> {
        self.calls.push(Call::Take);
        self.answers.pop_front().unwrap_or(Ok(Sent::Done))?;
        self.connected = true;
        Ok(())
    }

    async fn send(&mut self, input: DriveInput) -> Result<Sent, DriveError> {
        self.connected = true;
        self.calls.push(Call::Send(input));
        self.answers.pop_front().unwrap_or(Ok(Sent::Done))
    }

    async fn send_press(&mut self, input: DriveInput, press: Press) -> Result<Sent, DriveError> {
        self.presses.push(press);
        self.send(input).await
    }

    async fn load(&mut self, input: DriveInput) -> Result<(), DriveError> {
        let stop = input == DriveInput::Stop;
        self.calls.push(Call::Load(input));
        self.answers.pop_front().unwrap_or(Ok(Sent::Done))?;
        self.opening = !stop;
        Ok(())
    }

    async fn copy(&mut self, cut: bool) -> Result<String, DriveError> {
        self.calls.push(Call::Copy(cut));
        Ok(self.selection.clone())
    }

    async fn paste(&mut self, text: String) -> Result<(), DriveError> {
        self.calls.push(Call::Paste(text));
        Ok(())
    }

    async fn cancel_composition(&mut self) {
        self.calls.push(Call::CancelComposition);
    }

    async fn set_density(&mut self, scale: f64) -> bool {
        self.calls.push(Call::Density(scale));
        true
    }

    async fn lay_out(&mut self, size: [f64; 2], scale: f64) -> bool {
        self.calls.push(Call::LayOut(size, scale));
        let taken = self.refuses_layout == 0;
        self.refuses_layout = self.refuses_layout.saturating_sub(1);
        taken
    }

    fn polls(&self) -> bool {
        self.polls
    }

    async fn watched(&mut self, poll: bool) -> Result<Option<WatchedDialogState>, DriveError> {
        if !self.asked {
            return Ok(None);
        }
        self.calls.push(Call::Watched { poll });
        if poll {
            tokio::time::sleep(self.poll_takes).await;
        }
        Ok(Some(self.shows()))
    }

    async fn answer(
        &mut self,
        id: u64,
        accept: bool,
        _text: Option<String>,
    ) -> Result<Option<WatchedDialogState>, DriveError> {
        if self.dialog != Some(id) {
            return Ok(None);
        }
        self.calls.push(Call::Answer(id, accept));
        self.dialog = None;
        Ok(Some(self.shows()))
    }

    async fn hand_back(&mut self) -> Result<(), DriveError> {
        self.calls.push(Call::HandBack);
        self.connected = false;
        self.opening = false;
        Ok(())
    }

    fn hang_up(&mut self) {
        self.calls.push(Call::HangUp);
        self.connected = false;
        self.seen = None;
        self.opening = false;
    }
}

#[derive(Default)]
struct FakeWindow {
    frame: Mutex<Option<Frame>>,
    updates: Mutex<Vec<Update>>,
    clipboard: Mutex<Option<String>>,
    /// The window goes away after this many updates.
    closes_after: Option<usize>,
    /// It shows popups in the page area until they are closed there.
    holds_popups: bool,
    /// What it draws, for a window that draws from one state.
    state: Mutex<State>,
    steps: Mutex<Vec<Step>>,
}

impl FakeWindow {
    fn updates(&self) -> Vec<Update> {
        self.updates.lock().unwrap().clone()
    }

    fn state(&self) -> State {
        self.state.lock().unwrap().clone()
    }
}

impl Screen for FakeWindow {
    fn put_frame(&self, frame: Frame) -> bool {
        self.frame.lock().unwrap().replace(frame).is_none()
    }
}

impl Window for FakeWindow {
    async fn update(&self, update: Update) -> bool {
        self.state.lock().unwrap().apply(&update);
        let mut updates = self.updates.lock().unwrap();
        updates.push(update);
        self.closes_after.is_none_or(|limit| updates.len() < limit)
    }

    fn copied(&self, text: &str, _after_copy: bool) {
        if !text.is_empty() {
            *self.clipboard.lock().unwrap() = Some(text.to_owned());
        }
    }

    fn paste_text(&self, held: Option<String>, _after_copy: bool) -> Option<String> {
        held.or_else(|| self.clipboard.lock().unwrap().clone())
    }

    fn holds_popups(&self) -> bool {
        self.holds_popups
    }

    fn load_answered(&self, id: u64) {
        self.state.lock().unwrap().answered_load = id;
    }

    fn settled(&self, step: Step, driving: bool) {
        self.state.lock().unwrap().settle(step, driving);
        self.steps.lock().unwrap().push(step);
    }
}

/// Runs the person's `commands` through the loop, one batch each, as when
/// every one arrives after the round trip of the one before.
async fn drive(tab: &mut FakeTab, commands: impl IntoIterator<Item = Command>) -> Vec<Update> {
    let window = FakeWindow::default();
    drive_in(tab, &window, commands).await;
    window.updates()
}

async fn drive_in(
    tab: &mut FakeTab,
    window: &FakeWindow,
    commands: impl IntoIterator<Item = Command>,
) {
    drive_on(&mut Control::default(), tab, window, commands).await;
}

/// As [`drive_in`], going on from what `control` holds.
async fn drive_on(
    control: &mut Control,
    tab: &mut FakeTab,
    window: &FakeWindow,
    commands: impl IntoIterator<Item = Command>,
) {
    for command in commands {
        let (queue, mut queued) = mpsc::unbounded_channel();
        queue.send(command).unwrap();
        drop(queue);
        assert!(
            control.run(tab, window, &mut queued).await,
            "the window is there"
        );
    }
}

#[tokio::test]
async fn the_first_press_or_key_takes_the_tab_and_the_rest_of_a_gesture_does_not() {
    let mut tab = FakeTab::default();
    let wheel = DriveInput::Wheel {
        x: 1.0,
        y: 1.0,
        delta_x: 0.0,
        delta_y: 4.0,
    };
    let updates = drive(
        &mut tab,
        [moved(1.0, false), wheel, up(), moved(2.0, true)].map(input),
    )
    .await;
    assert_eq!(tab.calls, [], "nothing reaches a tab nobody drives");
    assert_eq!(updates, []);

    let updates = drive(&mut tab, [down(), up(), down()].map(input)).await;
    assert_eq!(tab.sent(), [&down(), &up(), &down()]);
    assert_eq!(updates, [Update::Driving, Update::Clicked]);

    let mut tab = FakeTab::default();
    let updates = drive(&mut tab, [key("Tab"), key("Tab")].map(input)).await;
    assert_eq!(updates, [Update::Driving], "a key takes it once");
    assert!(tab.driving());
}

#[tokio::test]
async fn history_with_nowhere_to_go_leaves_the_tab_with_whoever_has_it() {
    let nowhere = || Err(DriveError::NavigationFailed("No page that way.".into()));
    // The person drives: they keep the tab and hear nothing.
    let mut tab = FakeTab::answering([Ok(Sent::Done), nowhere(), nowhere()]);
    let updates = drive(
        &mut tab,
        [key("a"), DriveInput::Back, DriveInput::Forward].map(input),
    )
    .await;
    assert_eq!(updates, [Update::Driving]);
    assert!(tab.driving());
    assert!(!tab.calls.contains(&Call::HangUp));

    // Nobody drives: the press that failed does not take it.
    let mut tab = FakeTab::answering([nowhere()]);
    let updates = drive(&mut tab, [input(DriveInput::Back)]).await;
    assert_eq!(updates, []);
    assert!(!tab.driving());

    // Any other input that fails to navigate loses the tab.
    let mut tab = FakeTab::answering([Ok(Sent::Done), nowhere()]);
    let open = DriveInput::Navigate {
        url: "https://example.com/".into(),
    };
    let updates = drive(&mut tab, [key("a"), open].map(input)).await;
    assert_eq!(
        updates,
        [
            Update::Driving,
            Update::DriveFailed("No page that way.".into())
        ]
    );
    assert!(!tab.driving());
}

#[tokio::test]
async fn a_dialog_an_input_opens_keeps_the_tab_with_the_person() {
    let dialog = |notice: &str| Err(DriveError::Dialog(Some(notice.into())));
    let mut tab = FakeTab::answering([dialog("An alert."), dialog("A prompt.")]);
    let updates = drive(&mut tab, [down(), key("Enter")].map(input)).await;
    assert_eq!(
        updates,
        [
            // The press that took the tab opened it.
            Update::Dialog(true, "An alert.".into()),
            Update::Dialog(false, "A prompt.".into()),
        ]
    );
    assert!(tab.driving());
    assert!(!tab.calls.contains(&Call::HangUp));

    // A window that hears of dialogs another way is told nothing here.
    let mut tab = FakeTab::answering([Err(DriveError::Dialog(None))]);
    tab.own = true;
    assert_eq!(drive(&mut tab, [input(down())]).await, []);
}

#[tokio::test]
async fn a_composition_is_cancelled_only_while_the_person_drives() {
    let mut tab = FakeTab::default();
    let compose = DriveInput::Compose {
        text: "^".into(),
        selection: None,
    };
    let updates = drive(
        &mut tab,
        [
            Command::CancelComposition,
            input(compose.clone()),
            Command::CancelComposition,
            Command::HandBack,
            Command::CancelComposition,
        ],
    )
    .await;
    assert_eq!(updates, [Update::Driving], "composing takes the tab");
    assert_eq!(
        tab.calls,
        [
            Call::Send(compose),
            Call::CancelComposition,
            // After the hand back the tab is the agents': no cancel.
            Call::HandBack,
        ]
    );
}

#[tokio::test]
async fn a_lost_connection_drops_the_driver_and_tells_the_person() {
    let lost = "Could not connect to the browser service.";
    let mut tab = FakeTab::answering([
        Ok(Sent::Popup(color(7))),
        Err(DriveError::Failed(lost.into())),
    ]);
    let updates = drive(
        &mut tab,
        [
            input(DriveInput::Click {
                x: 1.0,
                y: 1.0,
                count: 1,
                extend: false,
            }),
            input(key("a")),
            // The popup of the drive that failed takes no pick, and a
            // hover does not take the tab again.
            input(pick(7)),
            input(moved(1.0, false)),
            Command::Copy {
                cut: false,
                after_copy: false,
                done: CopyDone::default(),
            },
            input(key("b")),
        ],
    )
    .await;
    assert_eq!(
        updates,
        [
            Update::Driving,
            Update::Popup(color(7), 0),
            Update::DriveFailed(lost.into()),
            // The next key takes the tab anew.
            Update::Driving,
        ]
    );
    assert_eq!(
        tab.calls[1..],
        [Call::Send(key("a")), Call::HangUp, Call::Send(key("b"))]
    );
}

#[tokio::test]
async fn hand_back_gives_the_tab_back_and_closes_its_popups() {
    let mut tab = FakeTab::answering([Ok(Sent::Popup(color(7)))]);
    let updates = drive(
        &mut tab,
        [
            input(down()),
            Command::HandBack,
            // The release of the press handed back mid-gesture.
            input(up()),
            input(pick(7)),
        ],
    )
    .await;
    assert_eq!(updates, [Update::Driving], "the held popup is never shown");
    assert_eq!(tab.calls, [Call::Send(down()), Call::HandBack]);
    assert!(!tab.driving());
}

#[tokio::test]
async fn a_popup_a_press_answers_shows_once_the_button_is_up() {
    let mut tab = FakeTab::answering([Ok(Sent::Done), Ok(Sent::Popup(color(7)))]);
    let updates = drive(
        &mut tab,
        [
            input(key("a")),
            Command::Dismissed(4),
            input(down()),
            input(moved(2.0, true)),
            // A dismissal after the press that answered: the count it was
            // sent under tells the window the popup is stale.
            Command::Dismissed(5),
            input(up()),
            input(pick(7)),
            // A press closes the popup: a late pick goes nowhere.
            input(down()),
            input(pick(7)),
            input(pick(8)),
        ],
    )
    .await;
    assert_eq!(
        updates,
        [
            Update::Driving,
            Update::Clicked,
            Update::Popup(color(7), 4),
            Update::Clicked,
        ]
    );
    assert_eq!(
        tab.sent(),
        [
            &key("a"),
            &down(),
            &moved(2.0, true),
            &up(),
            &pick(7),
            &down()
        ]
    );

    // The popup closed in the page meanwhile: the pick is dropped quietly.
    let mut tab = FakeTab::answering([
        Ok(Sent::Popup(color(7))),
        Err(DriveError::NotInteractable("Gone.".into())),
    ]);
    let click = DriveInput::Click {
        x: 1.0,
        y: 1.0,
        count: 1,
        extend: false,
    };
    let updates = drive(&mut tab, [click, pick(7)].map(input)).await;
    assert_eq!(updates, [Update::Driving, Update::Popup(color(7), 0)]);
    assert!(tab.driving());
}

#[tokio::test]
async fn a_hover_reports_the_cursor_of_the_page() {
    let mut tab = FakeTab::answering([Ok(Sent::Done), Ok(Sent::Cursor("pointer".into()))]);
    let updates = drive(&mut tab, [key("a"), moved(3.0, false)].map(input)).await;
    assert_eq!(updates, [Update::Driving, Update::Cursor(PageCursor::Hand)]);
}

#[tokio::test]
async fn copy_and_paste_use_the_clipboard_in_command_order_while_driving() {
    let window = FakeWindow::default();
    *window.clipboard.lock().unwrap() = Some("before".into());
    let mut tab = FakeTab {
        selection: "Grüße".into(),
        ..FakeTab::default()
    };
    let (ignored, copied) = (CopyDone::default(), CopyDone::default());
    drive_in(
        &mut tab,
        &window,
        [
            // Neither takes the tab.
            Command::Copy {
                cut: false,
                after_copy: false,
                done: ignored.clone(),
            },
            paste_after_copy(),
            input(key("a")),
            Command::Copy {
                cut: true,
                after_copy: false,
                done: copied.clone(),
            },
            // Pressed while the copy ran: it pastes what was copied.
            paste_after_copy(),
            Command::Paste {
                held: Some("held".into()),
                after_copy: false,
            },
        ],
    )
    .await;
    assert!(ignored.get() && copied.get());
    assert_eq!(
        tab.calls,
        [
            Call::Send(key("a")),
            Call::Copy(true),
            Call::Paste("Grüße".into()),
            Call::Paste("held".into()),
        ]
    );

    // Nothing selected keeps the clipboard as it was.
    tab.selection.clear();
    let done = CopyDone::default();
    let copy = Command::Copy {
        cut: false,
        after_copy: false,
        done: done.clone(),
    };
    drive_in(&mut tab, &window, [copy]).await;
    assert!(done.get());
    assert_eq!(window.paste_text(None, true).as_deref(), Some("Grüße"));
}

#[tokio::test]
async fn the_display_density_reaches_the_tab_once_the_next_gesture_is_over() {
    let mut tab = FakeTab::default();
    drive(
        &mut tab,
        [
            Command::Density(2.0),
            input(down()),
            input(moved(2.0, true)),
            input(up()),
            input(key("a")),
        ],
    )
    .await;
    assert_eq!(
        tab.calls,
        [
            Call::Send(down()),
            Call::Send(moved(2.0, true)),
            Call::Send(up()),
            Call::Density(2.0),
            Call::Send(key("a")),
        ]
    );
}

/// The frames can come over another connection, which still is one.
#[tokio::test(start_paused = true)]
async fn a_person_who_only_looks_on_hears_that_the_tab_is_no_longer_theirs() {
    let mut tab = FakeTab {
        loses: true,
        ..FakeTab::default()
    };
    let window = FakeWindow::default();
    let (queue, mut queued) = mpsc::unbounded_channel();
    queue.send(input(key("a"))).unwrap();
    let mut control = Control::default();
    let run = control.run(&mut tab, &window, &mut queued);
    let waited = tokio::time::timeout(Duration::from_secs(9), run).await;
    assert!(waited.is_err(), "the loop goes on");
    assert_eq!(tab.calls.last(), Some(&Call::HangUp));
    let told = Update::DriveFailed("lost".into());
    assert_eq!(window.updates(), [Update::Driving, told], "once");
}

#[tokio::test(start_paused = true)]
async fn a_page_area_the_tab_did_not_take_is_sent_again() {
    let mut tab = FakeTab {
        own: true,
        refuses_layout: 2,
        ..FakeTab::default()
    };
    let window = FakeWindow::default();
    let (queue, mut queued) = mpsc::unbounded_channel();
    let view = |width| Command::View {
        size: [width, 600.0],
        scale: 9.0,
    };
    queue.send(view(800.0)).unwrap();
    queue.send(view(900.0)).unwrap();
    let mut control = Control::default();
    let run = control.run(&mut tab, &window, &mut queued);
    let waited = tokio::time::timeout(VIEW_RETRY * 10, run).await;
    assert!(waited.is_err(), "the loop waits for input");
    let laid_out = || Call::LayOut([900.0, 600.0], MAX_DRIVE_SCALE);
    assert_eq!(
        tab.calls,
        [laid_out(), laid_out(), laid_out()],
        "asked until the tab took it, then no more"
    );
}

struct FakeFrames(VecDeque<Result<Frame, String>>);

impl Frames for FakeFrames {
    async fn next(&mut self) -> Result<Frame, String> {
        match self.0.pop_front() {
            Some(next) => next,
            None => std::future::pending().await,
        }
    }
}

fn frame(image: &'static [u8]) -> Result<Frame, String> {
    Ok(Frame {
        image: image.into(),
        css_size: None,
        url: None,
    })
}

#[tokio::test]
async fn frames_reach_the_window_until_the_watch_ends() {
    let mut frames = FakeFrames(
        [
            frame(b"one"),
            frame(b"two"),
            Err("The watched tab closed.".into()),
        ]
        .into(),
    );
    let mut tab = FakeTab::default();
    let window = FakeWindow::default();
    // The window's side stays open: only the frames end the watch.
    let (queue, mut queued) = mpsc::unbounded_channel();
    queue.send(input(key("a"))).unwrap();
    let ended = run(&mut frames, &mut tab, &window, &mut queued).await;
    assert_eq!(ended, Err("The watched tab closed.".into()));
    let newest = window.frame.lock().unwrap().take().unwrap();
    assert_eq!(&newest.image[..], b"two", "replaced, not queued");
    // The window is told once per frame it has not drawn yet.
    let told = window.updates();
    assert_eq!(
        told.iter().filter(|u| **u == Update::Frame).count(),
        1,
        "{told:?}"
    );
}

#[tokio::test]
async fn the_loop_stops_when_the_window_is_gone_and_watches_on_without_input() {
    let window = FakeWindow {
        closes_after: Some(1),
        ..FakeWindow::default()
    };
    let mut tab = FakeTab::default();
    let (queue, mut queued) = mpsc::unbounded_channel();
    queue.send(input(key("a"))).unwrap();
    let mut frames = FakeFrames(VecDeque::new());
    assert_eq!(
        run(&mut frames, &mut tab, &window, &mut queued).await,
        Ok(())
    );

    // The window dropped its input side: frames still end the watch.
    let window = FakeWindow::default();
    let (queue, mut queued) = mpsc::unbounded_channel();
    drop(queue);
    let mut frames = FakeFrames([frame(b"one"), Err("gone".into())].into());
    assert_eq!(
        run(&mut frames, &mut tab, &window, &mut queued).await,
        Err("gone".into())
    );
}

/// Runs `commands` for a window that draws from one state and holds its
/// popups, and gives that state back.
async fn drive_state(tab: &mut FakeTab, commands: impl IntoIterator<Item = Command>) -> State {
    let window = FakeWindow {
        holds_popups: true,
        ..FakeWindow::default()
    };
    drive_in(tab, &window, commands).await;
    window.state()
}

fn asked() -> FakeTab {
    FakeTab {
        asked: true,
        ..FakeTab::default()
    }
}

#[tokio::test]
async fn a_tab_taken_only_when_asked_takes_no_input_before_and_after() {
    let mut tab = asked();
    let state = drive_state(&mut tab, [down(), up(), key("a")].map(input)).await;
    assert_eq!(tab.calls, [], "a press does not take it");
    assert!(!state.driving);

    let window = FakeWindow::default();
    let commands = [
        Command::TakeControl,
        input(key("a")),
        Command::HandBack,
        input(key("b")),
    ];
    drive_in(&mut tab, &window, commands).await;
    assert_eq!(
        tab.calls,
        [
            Call::Take,
            Call::Watched { poll: false },
            Call::Send(key("a")),
            Call::HandBack,
            Call::Watched { poll: false },
        ]
    );
    assert_eq!(
        window.steps.lock().unwrap()[..],
        [Step::Asked, Step::Other, Step::Asked, Step::Other]
    );
    let state = window.state();
    assert!(!state.driving);
    assert_eq!(state.transition, 2, "the take and the hand back");
    assert_eq!(state.error, None);
}

#[tokio::test]
async fn taking_a_tab_that_refuses_tells_the_person_and_keeps_the_notice_through_polls() {
    let refused = "Someone else controls this tab.";
    let mut tab = FakeTab {
        asked: true,
        answers: [Err(DriveError::Failed(refused.into()))].into(),
        ..FakeTab::default()
    };
    let window = FakeWindow::default();
    drive_in(&mut tab, &window, [Command::TakeControl]).await;
    assert_eq!(tab.calls, [Call::Take, Call::HangUp]);
    let mut state = window.state();
    assert!(!state.driving);
    assert_eq!(state.error.as_deref(), Some(refused));
    assert_eq!(state.transition, 1, "the person sees how it went");
    // A poll that goes well is no answer to the person.
    state.settle(Step::Poll, false);
    assert_eq!(state.error.as_deref(), Some(refused));
    state.settle(Step::Asked, false);
    assert_eq!(state.error, None);
}

/// #1196: what the person sent before they could read it is no answer to it.
#[tokio::test]
async fn why_control_ended_outlasts_what_was_queued_behind_the_input_that_failed() {
    let why = "The browser did not answer.";
    let mut tab = FakeTab::of(true, [Err(DriveError::Failed(why.into()))]);
    let window = FakeWindow::default();
    let view = Command::View {
        size: [900.0, 700.0],
        scale: 1.0,
    };
    let queued = [input(up()), input(key("a")), view];
    let commands = [Command::TakeControl, input(down())];
    drive_in(&mut tab, &window, commands.into_iter().chain(queued)).await;
    let state = window.state();
    assert!(!state.driving);
    assert_eq!(state.error.as_deref(), Some(why));

    drive_in(&mut tab, &window, [Command::TakeControl]).await;
    let state = window.state();
    assert!(state.driving);
    assert_eq!(state.error, None);
}

#[tokio::test]
async fn a_dialog_holds_input_back_until_the_person_answers_it() {
    let mut tab = asked();
    let window = FakeWindow::default();
    drive_in(&mut tab, &window, [Command::TakeControl]).await;
    // As after a poll: the driver knows of it.
    (tab.dialog, tab.seen) = (Some(3), Some(3));
    let commands = [
        input(key("a")),
        Command::Copy {
            cut: false,
            after_copy: false,
            done: CopyDone::default(),
        },
        // An answer to a dialog that is not the one open goes nowhere.
        Command::Answer {
            id: 2,
            accept: true,
            text: None,
        },
        Command::Answer {
            id: 3,
            accept: true,
            text: None,
        },
        input(key("b")),
    ];
    drive_in(&mut tab, &window, commands).await;
    assert_eq!(
        tab.calls_since_taken(),
        [&Call::Answer(3, true), &Call::Send(key("b"))]
    );
    let state = window.state();
    assert!(state.driving && state.dialog.is_none());
    assert_eq!(state.transition, 3, "the take and both answers");
}

#[tokio::test]
async fn a_dialog_in_the_way_of_input_is_read_and_shown() {
    let mut tab = FakeTab {
        asked: true,
        answers: [Ok(Sent::Done), Err(DriveError::Dialog(None))].into(),
        ..FakeTab::default()
    };
    let window = FakeWindow::default();
    drive_in(&mut tab, &window, [Command::TakeControl]).await;
    // The page opens it as the click lands.
    tab.dialog = Some(4);
    drive_in(&mut tab, &window, [input(down())]).await;
    let state = window.state();
    assert_eq!(state.dialog.map(|open| open.id), Some(4));
    assert!(state.driving, "the person keeps the tab");
    assert_eq!(state.error, None);
    assert!(!tab.calls.contains(&Call::HangUp));
}

#[tokio::test]
async fn a_load_holds_input_back_and_a_stop_lets_it_through() {
    let mut tab = asked();
    let window = FakeWindow::default();
    let open = DriveInput::Navigate {
        url: "https://example.com/".into(),
    };
    let shift = Press {
        shift: true,
        ..Press::default()
    };
    let commands = [
        Command::TakeControl,
        input(down()),
        Command::Load {
            id: 1,
            input: open.clone(),
        },
        // The release of the press from before the load, and a key.
        Command::Press(up(), shift),
        input(key("a")),
    ];
    let mut control = Control::default();
    drive_on(&mut control, &mut tab, &window, commands).await;
    assert!(window.state().opening && window.state().loading);
    assert_eq!(window.state().answered_load, 1);
    assert_eq!(
        tab.calls_since_taken(),
        [&Call::Send(down()), &Call::Load(open)],
        "the page that goes takes no input"
    );

    let stop = Command::Load {
        id: 2,
        input: DriveInput::Stop,
    };
    drive_on(&mut control, &mut tab, &window, [stop, input(key("b"))]).await;
    assert!(!window.state().opening);
    assert_eq!(
        tab.calls_since_taken()[2..],
        [
            &Call::Load(DriveInput::Stop),
            // The release owed from before the load goes first.
            &Call::Send(up()),
            &Call::Send(key("b")),
        ]
    );
    assert_eq!(tab.presses, [shift], "with the keys held then");
}

#[tokio::test]
async fn a_load_that_fails_says_why_and_keeps_the_tab_for_either_driver() {
    for asked in [false, true] {
        let nowhere = "There is no later page.";
        let mut tab = FakeTab::of(asked, [Err(DriveError::NavigationFailed(nowhere.into()))]);
        let load = Command::Load {
            id: 5,
            input: DriveInput::Forward,
        };
        let state = drive_state(&mut tab, [take(asked), load]).await;
        assert_eq!(state.load_failure, Some((5, nowhere.into())), "{asked}");
        assert!(state.driving && state.error.is_none(), "{asked}");
        assert!(!tab.calls.contains(&Call::HangUp), "{asked}");
    }
}

#[tokio::test]
async fn a_popup_the_window_holds_keeps_other_input_out_until_it_is_closed() {
    let mut tab = FakeTab {
        asked: true,
        answers: [Ok(Sent::Done), Ok(Sent::Popup(color(7)))].into(),
        ..FakeTab::default()
    };
    let window = FakeWindow {
        holds_popups: true,
        ..FakeWindow::default()
    };
    let click = DriveInput::Click {
        x: 1.0,
        y: 1.0,
        count: 1,
        extend: false,
    };
    let commands = [
        Command::TakeControl,
        input(click.clone()),
        // Queued before the window showed the popup.
        input(key("a")),
        input(moved(2.0, false)),
        Command::Copy {
            cut: false,
            after_copy: false,
            done: CopyDone::default(),
        },
        input(pick(7)),
    ];
    let mut control = Control::default();
    drive_on(&mut control, &mut tab, &window, commands).await;
    assert_eq!(
        tab.calls_since_taken(),
        [&Call::Send(click), &Call::Send(pick(7))]
    );
    assert_eq!(window.state().popup.as_deref(), Some(&color(7)));

    // Another popup's close changes nothing; this one's frees the page.
    drive_on(&mut control, &mut tab, &window, [Command::ClosePopup(8)]).await;
    assert!(window.state().popup.is_some());
    let commands = [Command::ClosePopup(7), input(key("b")), input(pick(7))];
    drive_on(&mut control, &mut tab, &window, commands).await;
    assert_eq!(window.state().popup, None);
    assert_eq!(
        tab.sent().last(),
        Some(&&key("b")),
        "a late pick is dropped"
    );
    assert_eq!(window.updates().last(), Some(&Update::PopupClosed));
}

#[tokio::test]
async fn a_right_click_the_service_does_not_know_is_not_sent_on() {
    let mut tab = FakeTab {
        asked: true,
        answers: [Ok(Sent::Done), Ok(Sent::Unsupported)].into(),
        ..FakeTab::default()
    };
    let right_click = DriveInput::RightClick { x: 1.0, y: 1.0 };
    let state = drive_state(&mut tab, [Command::TakeControl, input(right_click)]).await;
    assert!(state.right_click_notice && state.driving);
}

#[tokio::test]
async fn a_driver_without_the_keys_presses_plainly_and_never_the_wrong_button() {
    /// It has only what each driver must have.
    struct Plain(Vec<DriveInput>);

    impl Drive for Plain {
        fn driving(&self) -> bool {
            true
        }

        async fn send(&mut self, input: DriveInput) -> Result<Sent, DriveError> {
            self.0.push(input);
            Ok(Sent::Done)
        }

        async fn copy(&mut self, _: bool) -> Result<String, DriveError> {
            Ok(String::new())
        }

        async fn paste(&mut self, _: String) -> Result<(), DriveError> {
            Ok(())
        }

        async fn cancel_composition(&mut self) {}

        async fn hand_back(&mut self) -> Result<(), DriveError> {
            Ok(())
        }

        fn hang_up(&mut self) {}
    }

    let mut plain = Plain(Vec::new());
    for middle in [false, true] {
        let press = Press {
            middle,
            platform: true,
            ..Press::default()
        };
        let sent = plain.send_press(down(), press).await.ok();
        assert_eq!(matches!(sent, Some(Sent::Unsupported)), middle);
    }
    assert_eq!(plain.0, [down()]);
}

#[tokio::test]
async fn either_driver_loses_and_gives_back_the_tab_the_same_way() {
    for asked in [false, true] {
        // A lost connection drops the driver and tells the person.
        let lost = "Could not connect to the browser service.";
        let mut tab = FakeTab::of(asked, [Err(DriveError::Failed(lost.into()))]);
        let window = FakeWindow::default();
        drive_in(&mut tab, &window, [take(asked), input(key("b"))]).await;
        let told: Vec<_> = window.updates();
        assert!(
            told.contains(&Update::DriveFailed(lost.into())),
            "{asked}: {told:?}"
        );
        assert_eq!(
            tab.calls_since_taken(),
            [&Call::Send(key("b")), &Call::HangUp]
        );
        let state = window.state();
        assert!(!state.driving, "{asked}");
        assert_eq!(state.error.as_deref(), Some(lost), "{asked}");

        // The person takes it again, composes, and hands it back.
        let compose = DriveInput::Compose {
            text: "^".into(),
            selection: None,
        };
        let mut tab = FakeTab::of(asked, []);
        let window = FakeWindow::default();
        let commands = [
            take(asked),
            input(compose.clone()),
            Command::CancelComposition,
            Command::HandBack,
            Command::CancelComposition,
            input(up()),
        ];
        drive_in(&mut tab, &window, commands).await;
        assert_eq!(
            tab.calls_since_taken(),
            [
                &Call::Send(compose),
                &Call::CancelComposition,
                &Call::HandBack
            ],
            "{asked}"
        );
        assert!(!window.state().driving, "{asked}");
        assert_eq!(window.state().error, None, "{asked}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_driver_that_polls_is_asked_what_its_tab_shows_without_input() {
    let mut tab = FakeTab {
        asked: true,
        polls: true,
        dialog: Some(9),
        ..FakeTab::default()
    };
    let window = FakeWindow::default();
    let (_queue, mut queued) = mpsc::unbounded_channel();
    let mut control = Control::default();
    let run = control.run(&mut tab, &window, &mut queued);
    let waited = tokio::time::timeout(DIALOG_POLL * 2 + DIALOG_POLL / 2, run).await;
    assert!(waited.is_err(), "the loop goes on");
    assert_eq!(
        tab.calls,
        [
            Call::Watched { poll: true },
            Call::Watched { poll: true },
            Call::Watched { poll: true }
        ],
        "at once, then every poll"
    );
    assert_eq!(window.steps.lock().unwrap()[0], Step::Poll);
    let state = window.state();
    assert_eq!(state.dialog.map(|open| open.id), Some(9));
    assert_eq!(state.transition, 0, "nothing the person asked for");
}

#[tokio::test(start_paused = true)]
async fn commands_still_run_while_every_poll_overruns_its_interval() {
    let mut tab = FakeTab {
        asked: true,
        polls: true,
        poll_takes: DIALOG_POLL * 2,
        ..FakeTab::default()
    };
    let window = FakeWindow::default();
    let (queue, mut queued) = mpsc::unbounded_channel();
    queue.send(Command::Stop).unwrap();
    let run = super::drive(&mut tab, &window, &mut queued);
    let ended = tokio::time::timeout(DIALOG_POLL * 20, run).await;
    assert_eq!(ended, Ok(false), "Stop ran after the poll ahead of it");
}

#[tokio::test]
async fn stop_ends_the_loop_with_what_is_queued_behind_it_unsent() {
    let mut tab = FakeTab::default();
    let window = FakeWindow::default();
    let (queue, mut queued) = mpsc::unbounded_channel();
    for command in [input(key("a")), Command::Stop, input(key("b"))] {
        queue.send(command).unwrap();
    }
    assert!(!super::drive(&mut tab, &window, &mut queued).await);
    assert_eq!(tab.sent(), [&key("a")]);
}
