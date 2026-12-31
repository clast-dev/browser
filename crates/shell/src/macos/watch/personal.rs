use std::sync::Arc;
use std::time::Duration;

use clast_browser_kit::tab_control::{self, Drive, DriveError, Frames, Sent};
use clast_browser_kit::tabs::TabChange;
use clast_browser_sdk::{Bounds, DriveInput, Popup, PopupOption};
use clast_browser_view::personal::{
    DialogOutcome, DriveInput as EngineInput, Driven, EngineError, FrameStream, LoadState,
    PersonalContext as ChromiumContext, TabEvent, TabEventKind, TabId,
};
use tokio::sync::{broadcast, mpsc, oneshot};

use crate::PERSONAL_CRASHED;
use crate::macos::personal::{Reply, row};

use super::{Frame, FrameSlot, Stream, StreamWindow, Update, WatchStart, WatchUpdate};

impl Stream {
    pub(in crate::macos) fn personal(
        context: Arc<ChromiumContext>,
        start: WatchStart,
        updates: mpsc::Sender<Update>,
    ) -> Self {
        let (cancel, cancelled) = oneshot::channel::<()>();
        let worker = tokio::spawn(run(context, start, updates, cancelled));
        Self(tokio::spawn(async move {
            // Dropping Stream requests shutdown without interrupting input cleanup.
            let _cancel = cancel;
            let _ = worker.await;
        }))
    }
}

async fn run(
    context: Arc<ChromiumContext>,
    start: WatchStart,
    updates: mpsc::Sender<Update>,
    cancelled: oneshot::Receiver<()>,
) {
    let WatchStart {
        tab,
        slot,
        stop,
        mut drive,
        ..
    } = start;
    let tab = TabId(tab.0);
    let stop = async {
        tokio::select! {
            _ = stop => {}
            _ = cancelled => {}
            () = updates.closed() => {}
        }
    };
    tokio::pin!(stop);
    let window = StreamWindow {
        slot: slot.clone(),
        updates: updates.clone(),
    };
    let mut driver = PersonalDrive::new(context.clone(), tab.clone());
    // What the window says of a dialog that an agent has yet to answer.
    let mut waiting = None;
    let ended = async {
        let events = context.events().map_err(ended_message)?;
        let frames = tokio::select! {
            () = &mut stop => return Ok(()),
            result = start_frames(&context, &tab, &slot, &updates, &mut waiting) => result.map_err(ended_message)?,
        };
        let mut frames = PersonalFrames(frames);
        let ended = tokio::select! {
            () = &mut stop => Ok(()),
            result = tab_control::run(&mut frames, &mut driver, &window, &mut drive) => result,
            result = stream_page(&context, &tab, events, &slot, &updates, &mut waiting) => result,
        };
        // Keep the receiver until input is settled. A replacement stream for
        // this tab must acquire the screencast before it can dispatch input.
        driver.settle().await;
        ended
    };
    if let Err(message) = ended.await {
        notify(&updates, &slot, WatchUpdate::Ended(message)).await;
    }
}

async fn dismiss_dialog(
    context: &ChromiumContext,
    tab: &TabId,
    slot: &Arc<FrameSlot>,
    updates: &mpsc::Sender<Update>,
    waiting: &mut Option<String>,
) -> Result<(), EngineError> {
    let outcome = match context.dismiss_dialog(tab).await {
        Err(EngineError::NoDialog(_)) => None,
        outcome => outcome?,
    };
    if let Some(DialogOutcome::Left(kind)) = outcome {
        let message = format!(
            "The page waits on {}, which the agent can answer. Take control of the tab to dismiss it.",
            a_dialog(kind)
        );
        if waiting.as_ref() != Some(&message) {
            *waiting = Some(message.clone());
            say_waiting(updates, slot, Some(message)).await;
        }
        return Ok(());
    }
    if waiting.take().is_some() {
        say_waiting(updates, slot, None).await;
    }
    if let Some(DialogOutcome::Dismissed(kind)) = outcome {
        let message = format!(
            "Chromium dismissed {}. JavaScript dialogs are unavailable in personal tabs.",
            a_dialog(kind)
        );
        notify(updates, slot, WatchUpdate::Dialog(false, message)).await;
    }
    Ok(())
}

fn a_dialog(kind: &str) -> String {
    let article = if kind == "alert" { "an" } else { "a" };
    format!("{article} {kind} dialog")
}

async fn say_waiting(
    updates: &mpsc::Sender<Update>,
    slot: &Arc<FrameSlot>,
    message: Option<String>,
) {
    let waits = Update::Personal(Reply::DialogWaits(slot.clone(), message));
    let _ = updates.send(waits).await;
}

async fn start_frames(
    context: &ChromiumContext,
    tab: &TabId,
    slot: &Arc<FrameSlot>,
    updates: &mpsc::Sender<Update>,
    waiting: &mut Option<String>,
) -> Result<FrameStream, EngineError> {
    // A rapid return to the tab can race Chromium stopping its old screencast.
    let mut deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        dismiss_dialog(context, tab, slot, updates, waiting).await?;
        if waiting.is_some() {
            // No frame comes before the agent answers, however long it takes.
            tokio::time::sleep(Duration::from_millis(100)).await;
            deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            continue;
        }
        match context.frames(tab).await {
            // A timer can open a dialog between the check and Page.startScreencast.
            Err(EngineError::DialogOpen(_) | EngineError::DialogOpened(_))
                if tokio::time::Instant::now() < deadline =>
            {
                continue;
            }
            Err(EngineError::Busy(_)) if tokio::time::Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            result => return result,
        }
    }
}

struct PersonalFrames(FrameStream);

impl Frames for PersonalFrames {
    async fn next(&mut self) -> Result<Frame, String> {
        while self.0.changed().await.is_ok() {
            let frame = self.0.borrow_and_update().clone();
            if let Some(frame) = frame {
                return Ok(Frame {
                    image: frame.jpeg.into(),
                    css_size: Some(frame.css_size),
                    url: None,
                });
            }
        }
        Err("The personal page stopped streaming.".into())
    }
}

/// How often a page is asked whether it crashed: no event says so.
const CRASH_LOOK: Duration = Duration::from_millis(200);

/// The wait before a page is asked again that could not say where it is.
const REREAD: Duration = Duration::from_millis(100);

async fn stream_page(
    context: &ChromiumContext,
    tab: &TabId,
    mut events: broadcast::Receiver<TabEvent>,
    slot: &Arc<FrameSlot>,
    updates: &mpsc::Sender<Update>,
    waiting: &mut Option<String>,
) -> Result<(), String> {
    // The page may have finished loading before this stream showed it. One
    // that loads is asked for its link after that: it may not answer before.
    let mut loaded = true;
    let mut loads = context.loading();
    // The load state the window last heard.
    let mut told = None;
    let mut crashed = false;
    let mut look = tokio::time::interval(CRASH_LOOK);
    look.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        dismiss_dialog(context, tab, slot, updates, waiting)
            .await
            .map_err(ended_message)?;
        let info = context.tab_info(tab).await;
        let followed = loads.borrow_and_update().contains(tab);
        let loading = followed || context.opening(tab).await;
        match info {
            Ok(info) => {
                let row = row(clast_browser_sdk::Tab(tab.0.clone()), info, loading);
                let changed = Reply::Tab(TabChange::Changed(row));
                if updates.send(Update::Personal(changed)).await.is_err() {
                    return Ok(());
                }
                told = Some(loading);
            }
            Err(error @ (EngineError::UnknownTab(_) | EngineError::Crashed(_))) => {
                return Err(ended_message(error));
            }
            // A navigation can change the page while tab_info reads it. Its
            // remaining events trigger another read, and so does a load
            // state that the window has yet to hear.
            Err(_) => {}
        }
        if !loading
            && std::mem::take(&mut loaded)
            && let Ok(Some(link)) = context.search_link(tab).await
        {
            let tab = clast_browser_sdk::Tab(tab.0.clone());
            if updates.send(Update::SearchLink(tab, link)).await.is_err() {
                return Ok(());
            }
        }
        // One wait for all the events below: those of other tabs must not
        // put it off.
        let reread = tokio::time::sleep(REREAD);
        tokio::pin!(reread);
        loop {
            let event = tokio::select! {
                event = events.recv() => event,
                changed = loads.changed() => {
                    if changed.is_err() {
                        return Ok(());
                    }
                    if loads.borrow_and_update().contains(tab) == followed {
                        continue;
                    }
                    break;
                }
                // Also while the load's end may come without an event.
                _ = look.tick() => {
                    if context.crashed(tab).await != crashed {
                        crashed = !crashed;
                        let crash = Update::Personal(Reply::Crashed(slot.clone(), crashed));
                        if updates.send(crash).await.is_err() {
                            return Ok(());
                        }
                    }
                    continue;
                }
                () = &mut reread, if told != Some(loading) || loading != followed => break,
            };
            match event {
                Ok(event) if event.tab == *tab => match event.kind {
                    TabEventKind::Closed => return Ok(()),
                    TabEventKind::Load(LoadState::Complete) => {
                        loaded = true;
                        break;
                    }
                    TabEventKind::NavigationCommitted { .. }
                    | TabEventKind::NavigationFailed { .. }
                    | TabEventKind::UrlChanged { .. }
                    | TabEventKind::TitleChanged { .. }
                    | TabEventKind::Load(_)
                    | TabEventKind::Missed
                    | TabEventKind::DialogOpened(..)
                    | TabEventKind::DialogClosed => break,
                    _ => {}
                },
                Ok(_) => {}
                Err(broadcast::error::RecvError::Lagged(_)) => break,
                Err(broadcast::error::RecvError::Closed) => return Ok(()),
            }
        }
    }
}

fn ended_message(error: EngineError) -> String {
    match error {
        EngineError::UnknownTab(_) => "The personal tab closed.".into(),
        _ => format!("The personal page stopped streaming: {error}"),
    }
}

async fn notify(
    updates: &mpsc::Sender<Update>,
    slot: &Arc<FrameSlot>,
    update: WatchUpdate,
) -> bool {
    updates
        .send(Update::Watch(slot.clone(), update))
        .await
        .is_ok()
}

/// The person's own tab, for [`tab_control::run`]. It differs from a
/// service tab's driver in who has the tab and in how it stops, which is
/// why the two share the loop and not the driver:
///
/// - The tab is the person's from the start, a failed input does not lose
///   it and nobody takes it back: [`Drive::hand_back`] and
///   [`Drive::hang_up`] do nothing.
/// - A service tab's stream is aborted, and the service releases what its
///   connection held. Here nothing would, so the stream stops between
///   inputs and [`PersonalDrive::settle`] releases a held button and an
///   open composition itself, before the screencast goes to the next
///   stream of this tab.
struct PersonalDrive {
    context: Arc<ChromiumContext>,
    tab: TabId,
    pressed: bool,
    composing: bool,
}

impl PersonalDrive {
    fn new(context: Arc<ChromiumContext>, tab: TabId) -> Self {
        Self {
            context,
            tab,
            pressed: false,
            composing: false,
        }
    }

    async fn settle(&mut self) {
        self.cancel_composition().await;
        if self.pressed {
            let at = [-1.0, -1.0];
            let pressed = EngineInput::Move { at, pressed: true };
            let _ = self.context.drive(&self.tab, &pressed).await;
            let released = EngineInput::Up { at, count: 0 };
            let _ = self.context.drive(&self.tab, &released).await;
        }
    }
}

impl Drive for PersonalDrive {
    fn driving(&self) -> bool {
        true
    }

    async fn send(&mut self, input: DriveInput) -> Result<Sent, DriveError> {
        let engine = engine_input(&input).map_err(|error| refused(EngineError::Engine(error)))?;
        match &engine {
            EngineInput::Down { .. } | EngineInput::Move { pressed: true, .. } => {
                self.pressed = true
            }
            EngineInput::Compose { text, .. } if !text.is_empty() => self.composing = true,
            _ => {}
        }
        let reply = self.context.drive_popups(&self.tab, &engine).await;
        // As in the engine: a release that opens a dialog is one, and a page
        // that crashed holds nothing.
        let releases = matches!(engine, EngineInput::Up { .. } | EngineInput::Click { .. });
        match &reply {
            Ok(_) | Err(EngineError::DialogOpened(_)) if releases => self.pressed = false,
            Err(EngineError::PageCrashed) => (self.pressed, self.composing) = (false, false),
            _ => {}
        }
        let reply = reply.map_err(refused)?;
        match &engine {
            EngineInput::Down { .. } | EngineInput::Click { .. } | EngineInput::Text(_) => {
                self.composing = false;
            }
            EngineInput::Compose { text, .. } => self.composing = !text.is_empty(),
            _ => {}
        }
        Ok(match reply {
            Driven::Popup(popup) => Sent::Popup(shell_popup(popup)),
            Driven::Text(cursor) => Sent::Cursor(cursor),
            _ => Sent::Done,
        })
    }

    async fn copy(&mut self, cut: bool) -> Result<String, DriveError> {
        let copy = EngineInput::Copy { cut };
        let copied = self.context.drive(&self.tab, &copy).await;
        Ok(match copied.map_err(refused)? {
            Driven::Text(text) => text,
            _ => String::new(),
        })
    }

    async fn paste(&mut self, text: String) -> Result<(), DriveError> {
        let paste = EngineInput::Paste(text);
        let pasted = self.context.drive(&self.tab, &paste).await;
        pasted.map(|_| ()).map_err(refused)
    }

    async fn cancel_composition(&mut self) {
        let cancel = EngineInput::Compose {
            text: String::new(),
            selection: None,
        };
        if self.composing && self.context.drive(&self.tab, &cancel).await.is_ok() {
            self.composing = false;
        }
    }

    /// Never under a held button, whose gesture belongs to the layout it
    /// started on. The view's own density comes with it.
    async fn lay_out(&mut self, size: [f64; 2], scale: f64) -> bool {
        !self.pressed && self.context.set_view(&self.tab, size, scale).await.is_ok()
    }

    async fn hand_back(&mut self) -> Result<(), DriveError> {
        Ok(())
    }

    fn hang_up(&mut self) {}
}

fn refused(error: EngineError) -> DriveError {
    let message = match error {
        // The engine's own words are for an agent.
        EngineError::PageCrashed => PERSONAL_CRASHED.into(),
        _ => format!("Your input did not reach the tab: {error}"),
    };
    match error {
        // The page event handles dialogs, including those from timers.
        EngineError::DialogOpened(_) | EngineError::DialogOpen(_) => DriveError::Dialog(None),
        EngineError::NotInteractable(..) => DriveError::NotInteractable(message),
        _ => DriveError::Failed(message),
    }
}

fn engine_input(input: &DriveInput) -> Result<EngineInput, String> {
    input.check()?;
    Ok(match input {
        DriveInput::Click {
            x,
            y,
            count,
            extend,
        } => EngineInput::Click {
            at: [*x, *y],
            count: *count,
            extend: *extend,
        },
        DriveInput::RightClick { x, y } => EngineInput::RightClick { at: [*x, *y] },
        DriveInput::Down { x, y, count } => EngineInput::Down {
            at: [*x, *y],
            count: *count,
        },
        DriveInput::Up { x, y, count } => EngineInput::Up {
            at: [*x, *y],
            count: *count,
        },
        DriveInput::Move { x, y, pressed } => EngineInput::Move {
            at: [*x, *y],
            pressed: *pressed,
        },
        DriveInput::Wheel {
            x,
            y,
            delta_x,
            delta_y,
        } => EngineInput::Wheel([*x, *y], [*delta_x, *delta_y]),
        DriveInput::Scale { scale } => EngineInput::Scale(*scale),
        DriveInput::Text { text } => EngineInput::Text(text.clone()),
        DriveInput::Key { key } => EngineInput::Key(key.parse()?),
        DriveInput::Compose { text, selection } => EngineInput::Compose {
            text: text.clone(),
            selection: selection.map(|range| range.map(|index| index as usize)),
        },
        DriveInput::Paste { text } => EngineInput::Paste(text.clone()),
        DriveInput::Copy { cut } => EngineInput::Copy { cut: *cut },
        DriveInput::Choose { popup, index } => EngineInput::Choose {
            popup: *popup,
            index: *index,
        },
        DriveInput::Color { popup, value } => EngineInput::Color {
            popup: *popup,
            value: value.to_ascii_lowercase(),
        },
        DriveInput::Back => EngineInput::Back,
        DriveInput::Forward => EngineInput::Forward,
        DriveInput::Navigate { url } => EngineInput::Navigate(url.clone()),
        DriveInput::Reload => EngineInput::Reload,
        DriveInput::Stop => EngineInput::Stop,
    })
}

fn shell_popup(popup: clast_browser_view::personal::Popup) -> Popup {
    use clast_browser_view::personal::Popup as EnginePopup;
    let bounds = |b: clast_browser_view::personal::Bounds| Bounds {
        x: b.x,
        y: b.y,
        width: b.width,
        height: b.height,
    };
    match popup {
        EnginePopup::Select {
            id,
            bounds: rect,
            options,
            selected,
        } => Popup::Select {
            id,
            bounds: bounds(rect),
            options: options
                .into_iter()
                .map(|option| PopupOption {
                    index: option.index,
                    label: option.label,
                    value: option.value,
                    disabled: option.disabled,
                    group: option.group,
                })
                .collect(),
            selected,
        },
        EnginePopup::Color {
            id,
            bounds: rect,
            value,
        } => Popup::Color {
            id,
            bounds: bounds(rect),
            value,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::super::DriveCommand;
    use super::*;
    use clast_browser_view::personal::Personal;

    #[test]
    fn each_kind_of_dialog_has_its_article() {
        use clast_browser_engine::DialogKind::{Alert, BeforeUnload, Confirm, Prompt};
        assert_eq!(
            [Alert, Confirm, Prompt, BeforeUnload].map(|kind| a_dialog(kind.name())),
            [
                "an alert dialog",
                "a confirm dialog",
                "a prompt dialog",
                "a beforeunload dialog",
            ]
        );
    }

    #[tokio::test]
    async fn personal_page_with_a_pending_dialog_can_resume_streaming() {
        let state = tempfile::tempdir().unwrap();
        let mut browser = Personal::new(state.path().to_owned());
        let tab = browser.open().await.unwrap();
        let context = browser.context().unwrap().clone();
        let url =
            "data:text/html,<script>document.title=confirm('Continue?')?'yes':'cancelled'</script>";
        assert!(matches!(
            context.navigate(&tab, url).await,
            Err(EngineError::DialogOpened(_))
        ));
        let (watch, start) =
            super::super::Watching::personal(clast_browser_sdk::Tab(tab.0.clone()));
        let (updates, mut received) = mpsc::channel(16);
        let _stream = Stream::personal(context.clone(), start, updates);
        tokio::time::timeout(Duration::from_secs(5), async {
            let (mut notice, mut frame, mut cancelled) = (false, false, false);
            while !(notice && frame && cancelled) {
                match received.recv().await.unwrap() {
                    Update::Watch(_, WatchUpdate::Dialog(_, _)) => notice = true,
                    Update::Watch(_, WatchUpdate::Frame) => frame = watch.slot.take().is_some(),
                    Update::Personal(Reply::Tab(TabChange::Changed(row))) => {
                        cancelled |= row.title == "cancelled"
                    }
                    Update::Watch(_, WatchUpdate::Ended(reason)) => panic!("{reason}"),
                    _ => {}
                }
            }
        })
        .await
        .unwrap();
        browser.shutdown().await;
    }

    /// On show when its page crashes, and shown again after that.
    #[tokio::test]
    async fn a_crashed_personal_page_says_so_until_it_loads_again() {
        async fn until(received: &mut mpsc::Receiver<Update>, crashed: bool) {
            let heard = async {
                loop {
                    match received.recv().await.unwrap() {
                        Update::Personal(Reply::Crashed(_, now)) if now == crashed => return,
                        Update::Watch(_, WatchUpdate::DriveFailed(message)) => {
                            assert_eq!(message, PERSONAL_CRASHED);
                        }
                        Update::Watch(_, WatchUpdate::Ended(message)) => panic!("{message}"),
                        _ => {}
                    }
                }
            };
            let heard = tokio::time::timeout(Duration::from_secs(5), heard).await;
            heard.unwrap_or_else(|_| panic!("the window never hears crashed: {crashed}"));
        }
        let state = tempfile::tempdir().unwrap();
        let mut browser = Personal::new(state.path().to_owned());
        let tab = browser.open().await.unwrap();
        let context = browser.context().unwrap().clone();
        let show = || {
            let (watch, start) =
                super::super::Watching::personal(clast_browser_sdk::Tab(tab.0.clone()));
            let (updates, received) = mpsc::channel(16);
            let stream = Stream::personal(context.clone(), start, updates);
            (watch, received, stream)
        };
        let (watch, mut received, stream) = show();
        let _ = context.navigate(&tab, "chrome://crash").await;
        until(&mut received, true).await;
        drop((watch, received, stream));

        let (watch, mut received, _stream) = show();
        until(&mut received, true).await;
        // The click is refused in the words of the strip, and leaves no button down: the page still
        // takes a size once it is back.
        let (x, y) = (5.0, 5.0);
        for input in [
            DriveInput::Down { x, y, count: 1 },
            DriveInput::Up { x, y, count: 1 },
            DriveInput::Navigate {
                url: "about:blank".into(),
            },
        ] {
            watch.drive.send(DriveCommand::Input(input)).unwrap();
        }
        until(&mut received, false).await;
        let size = [640.0, 480.0];
        let view = DriveCommand::View { size, scale: 1.0 };
        watch.drive.send(view).unwrap();
        let sized = async {
            // An update comes only for the first frame that nobody took.
            while watch.slot.take().is_none_or(|f| f.css_size != Some(size)) {
                received.recv().await.unwrap();
            }
        };
        let sized = tokio::time::timeout(Duration::from_secs(5), sized).await;
        sized.expect("the page takes the size of its view");
        browser.shutdown().await;
    }

    #[tokio::test]
    async fn a_personal_page_streams_frames_and_reports_a_link_click() {
        let state = tempfile::tempdir().unwrap();
        let mut browser = Personal::new(state.path().to_owned());
        let tab = browser.open().await.unwrap();
        let context = browser.context().unwrap().clone();
        let fixture = tempfile::Builder::new().suffix(".html").tempfile().unwrap();
        std::fs::write(
            fixture.path(),
            "<style>a{position:absolute;inset:0}</style><a href='#next'>Next</a>",
        )
        .unwrap();
        let page = url::Url::from_file_path(fixture.path()).unwrap();
        context.navigate(&tab, page.as_str()).await.unwrap();
        let slot = Arc::new(FrameSlot::default());
        let (_stop, stopped) = oneshot::channel();
        let (drive, inputs) = mpsc::unbounded_channel();
        let (updates, mut received) = mpsc::channel(16);
        let start = WatchStart {
            session: String::new(),
            created_ms: None,
            tab: clast_browser_sdk::Tab(tab.0.clone()),
            slot: slot.clone(),
            stop: stopped,
            drive: inputs,
            files: None,
        };
        let _stream = Stream::personal(context.clone(), start, updates);
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            let mut shown = false;
            let mut reported = false;
            while !shown || !reported {
                match received.recv().await.unwrap() {
                    Update::Watch(_, WatchUpdate::Frame) => {
                        assert!(slot.take().unwrap().image.starts_with(&[0xff, 0xd8]));
                        shown = true;
                    }
                    Update::Personal(Reply::Tab(TabChange::Changed(row))) => {
                        assert_eq!(row.url, page.as_str());
                        reported = true;
                    }
                    Update::Watch(_, WatchUpdate::Ended(message)) => panic!("{message}"),
                    _ => {}
                }
            }
        })
        .await
        .expect("the initial frame and address arrive");
        drive
            .send(DriveCommand::Input(DriveInput::Click {
                x: 16.0,
                y: 16.0,
                count: 1,
                extend: false,
            }))
            .unwrap();
        let followed = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                match received.recv().await.unwrap() {
                    Update::Personal(Reply::Tab(TabChange::Changed(row)))
                        if row.url.ends_with("#next") =>
                    {
                        assert!(row.can_go_back);
                        return;
                    }
                    Update::Watch(
                        _,
                        WatchUpdate::Ended(message) | WatchUpdate::DriveFailed(message),
                    ) => {
                        panic!("{message}");
                    }
                    _ => {}
                }
            }
        })
        .await;
        if followed.is_err() {
            panic!(
                "the address after the click never arrived: {:?}",
                context.tab_info(&tab).await
            );
        }
        browser.shutdown().await;
    }
}
