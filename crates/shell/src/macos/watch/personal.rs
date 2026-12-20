use std::sync::Arc;
use std::time::Duration;

use clast_browser_sdk::{Bounds, DriveInput, MAX_DRIVE_SCALE, Popup, PopupOption};
use clast_browser_view::personal::{
    DriveInput as EngineInput, Driven, EngineError, FrameStream, LoadState,
    PersonalContext as ChromiumContext, TabEvent, TabEventKind, TabId,
};
use tokio::sync::{broadcast, mpsc, oneshot};

use super::{
    DriveCommand, Frame, FrameSlot, OpenPopup, PageCursor, Stream, Update, WatchStart, WatchUpdate,
    clipboard_text, coalesce, set_clipboard_text,
};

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
    let mut driver = PersonalDrive::default();
    let ended = async {
        let events = context.events().map_err(ended_message)?;
        let mut frames = tokio::select! {
            () = &mut stop => return Ok(()),
            result = start_frames(&context, &tab, &slot, &updates) => result.map_err(ended_message)?,
        };
        let ended = tokio::select! {
            () = &mut stop => Ok(()),
            result = stream_frames(&mut frames, &slot, &updates) => result,
            result = stream_page(&context, &tab, events, &slot, &updates) => result,
            () = driver.run(&context, &tab, &mut drive, &slot, &updates) => Ok(()),
        };
        // Keep the receiver until input is settled. A replacement stream for
        // this tab must acquire the screencast before it can dispatch input.
        driver.settle(&context, &tab).await;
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
) -> Result<(), EngineError> {
    match context.dismiss_dialog(tab).await {
        Ok(Some(kind)) => {
            let message = format!(
                "Chromium dismissed a {kind} dialog. JavaScript dialogs are unavailable in personal tabs."
            );
            notify(updates, slot, WatchUpdate::Dialog(false, message)).await;
        }
        Ok(None) | Err(EngineError::NoDialog(_)) => {}
        Err(error) => return Err(error),
    }
    Ok(())
}

async fn start_frames(
    context: &ChromiumContext,
    tab: &TabId,
    slot: &Arc<FrameSlot>,
    updates: &mpsc::Sender<Update>,
) -> Result<FrameStream, EngineError> {
    // A rapid return to the tab can race Chromium stopping its old screencast.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        dismiss_dialog(context, tab, slot, updates).await?;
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

async fn stream_frames(
    frames: &mut FrameStream,
    slot: &Arc<FrameSlot>,
    updates: &mpsc::Sender<Update>,
) -> Result<(), String> {
    while frames.changed().await.is_ok() {
        let frame = frames.borrow_and_update().clone();
        if let Some(frame) = frame
            && slot.put(Frame {
                image: frame.jpeg.into(),
                css_size: Some(frame.css_size),
                url: None,
            })
            && !notify(updates, slot, WatchUpdate::Frame).await
        {
            return Ok(());
        }
    }
    Err("The personal page stopped streaming.".into())
}

async fn stream_page(
    context: &ChromiumContext,
    tab: &TabId,
    mut events: broadcast::Receiver<TabEvent>,
    slot: &Arc<FrameSlot>,
    updates: &mpsc::Sender<Update>,
) -> Result<(), String> {
    // The page may have finished loading before this stream showed it.
    let mut loaded = true;
    loop {
        dismiss_dialog(context, tab, slot, updates)
            .await
            .map_err(ended_message)?;
        if std::mem::take(&mut loaded)
            && let Ok(Some(link)) = context.search_link(tab).await
        {
            let tab = clast_browser_sdk::Tab(tab.0.clone());
            if updates.send(Update::SearchLink(tab, link)).await.is_err() {
                return Ok(());
            }
        }
        match context.tab_info(tab).await {
            Ok(info) => {
                if updates
                    .send(Update::PersonalPage(slot.clone(), info))
                    .await
                    .is_err()
                {
                    return Ok(());
                }
            }
            Err(error @ (EngineError::UnknownTab(_) | EngineError::Crashed(_))) => {
                return Err(ended_message(error));
            }
            // A navigation can change the page while tab_info reads it. Its
            // remaining events will trigger another read.
            Err(_) => {}
        }
        loop {
            match events.recv().await {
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
                    | TabEventKind::DialogOpened(_)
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

/// How soon a page area the tab did not take (behind a dialog, say) is
/// sent again.
const VIEW_RETRY: Duration = Duration::from_millis(250);

#[derive(Default)]
struct PersonalDrive {
    /// The page area the tab is still to be laid out for
    /// ([`DriveCommand::View`]): never under a held button, whose gesture
    /// belongs to the layout it started on.
    view: Option<([f64; 2], f64)>,
    pressed: bool,
    composing: bool,
    dismissed: u64,
    popup: OpenPopup,
    pressed_popup: Option<(Popup, u64)>,
}

impl PersonalDrive {
    async fn run(
        &mut self,
        context: &ChromiumContext,
        tab: &TabId,
        drive: &mut mpsc::UnboundedReceiver<DriveCommand>,
        slot: &Arc<FrameSlot>,
        updates: &mpsc::Sender<Update>,
    ) {
        loop {
            let first = tokio::select! {
                first = drive.recv() => match first {
                    Some(first) => first,
                    None => return,
                },
                () = tokio::time::sleep(VIEW_RETRY), if self.view.is_some() && !self.pressed => {
                    self.lay_out(context, tab).await;
                    continue;
                }
            };
            for command in coalesce(first, drive) {
                let clicked = matches!(
                    command,
                    DriveCommand::Input(DriveInput::Click { .. } | DriveInput::Down { .. })
                );
                let response = self.dispatch(context, tab, command).await;
                if clicked && response.is_ok() && !notify(updates, slot, WatchUpdate::Clicked).await
                {
                    return;
                }
                let update = match response {
                    Ok(update) => update,
                    // The page event handles dialogs, including those from timers.
                    Err(EngineError::DialogOpened(_) | EngineError::DialogOpen(_)) => None,
                    Err(error) => Some(WatchUpdate::DriveFailed(format!(
                        "Your input did not reach the tab: {error}"
                    ))),
                };
                if let Some(update) = update
                    && !notify(updates, slot, update).await
                {
                    return;
                }
            }
        }
    }

    async fn dispatch(
        &mut self,
        context: &ChromiumContext,
        tab: &TabId,
        command: DriveCommand,
    ) -> Result<Option<WatchUpdate>, EngineError> {
        match command {
            DriveCommand::Input(input) if self.popup.admits(&input) => {
                return self.input(context, tab, input).await;
            }
            DriveCommand::Copy { cut, done } => {
                let copied = context.drive(tab, &EngineInput::Copy { cut }).await;
                if let Ok(Driven::Text(text)) = &copied
                    && !text.is_empty()
                {
                    set_clipboard_text(text);
                }
                done.set();
                copied?;
            }
            DriveCommand::Paste(held) => {
                if let Some(text) = held.or_else(clipboard_text) {
                    context.drive(tab, &EngineInput::Paste(text)).await?;
                }
            }
            DriveCommand::CancelComposition => {
                self.cancel_composition(context, tab).await;
            }
            DriveCommand::View { size, scale } => {
                self.view = Some((size, scale.clamp(1.0, MAX_DRIVE_SCALE)));
                self.lay_out(context, tab).await;
            }
            DriveCommand::Dismissed(count) => self.dismissed = count,
            // The view's own density came with [`DriveCommand::View`].
            DriveCommand::Density(_) | DriveCommand::HandBack | DriveCommand::Input(_) => {}
        }
        Ok(None)
    }

    /// Lays the tab out for the page area last reported, if it is not yet.
    async fn lay_out(&mut self, context: &ChromiumContext, tab: &TabId) {
        if let Some((size, scale)) = self.view.filter(|_| !self.pressed)
            && context.set_view(tab, size, scale).await.is_ok()
        {
            self.view = None;
        }
    }

    async fn input(
        &mut self,
        context: &ChromiumContext,
        tab: &TabId,
        input: DriveInput,
    ) -> Result<Option<WatchUpdate>, EngineError> {
        let engine = engine_input(&input).map_err(EngineError::Engine)?;
        self.popup.sending(&input);
        if matches!(engine, EngineInput::Down { .. } | EngineInput::Click { .. }) {
            self.pressed_popup = None;
        }
        match &engine {
            EngineInput::Down { .. } | EngineInput::Move { pressed: true, .. } => {
                self.pressed = true
            }
            EngineInput::Compose { text, .. } if !text.is_empty() => self.composing = true,
            _ => {}
        }
        let reply = match context.drive_popups(tab, &engine).await {
            Err(EngineError::NotInteractable(..))
                if matches!(
                    engine,
                    EngineInput::Choose { .. } | EngineInput::Color { .. }
                ) =>
            {
                return Ok(None);
            }
            reply => reply?,
        };
        if matches!(engine, EngineInput::Move { pressed: false, .. }) {
            let cursor = match reply {
                Driven::Text(cursor) => PageCursor::from_css(&cursor),
                _ => PageCursor::Arrow,
            };
            return Ok(Some(WatchUpdate::Cursor(cursor)));
        }
        if matches!(engine, EngineInput::Up { .. } | EngineInput::Click { .. }) {
            self.pressed = false;
        }
        match &engine {
            EngineInput::Down { .. } | EngineInput::Click { .. } | EngineInput::Text(_) => {
                self.composing = false;
            }
            EngineInput::Compose { text, .. } => self.composing = !text.is_empty(),
            _ => {}
        }
        self.lay_out(context, tab).await;
        let popup = match reply {
            Driven::Popup(popup) => {
                let popup = shell_popup(popup);
                self.popup.answered(&popup);
                Some((popup, self.dismissed))
            }
            _ => None,
        };
        let popup = match engine {
            EngineInput::Down { .. } => {
                self.pressed_popup = popup;
                None
            }
            EngineInput::Up { .. } => popup.or(self.pressed_popup.take()),
            _ => popup,
        };
        Ok(popup.map(|(popup, dismissed)| WatchUpdate::Popup(popup, dismissed)))
    }

    async fn cancel_composition(&mut self, context: &ChromiumContext, tab: &TabId) {
        if self.composing
            && context
                .drive(
                    tab,
                    &EngineInput::Compose {
                        text: String::new(),
                        selection: None,
                    },
                )
                .await
                .is_ok()
        {
            self.composing = false;
        }
    }

    async fn settle(&mut self, context: &ChromiumContext, tab: &TabId) {
        self.cancel_composition(context, tab).await;
        if self.pressed {
            let at = [-1.0, -1.0];
            let _ = context
                .drive(tab, &EngineInput::Move { at, pressed: true })
                .await;
            let _ = context.drive(tab, &EngineInput::Up { at, count: 0 }).await;
        }
    }
}

fn engine_input(input: &DriveInput) -> Result<EngineInput, String> {
    input.check()?;
    Ok(match input {
        DriveInput::Click { x, y, count } => EngineInput::Click {
            at: [*x, *y],
            count: *count,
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
    use super::*;
    use clast_browser_view::personal::Personal;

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
                    Update::PersonalPage(_, info) => cancelled |= info.title == "cancelled",
                    Update::Watch(_, WatchUpdate::Ended(reason)) => panic!("{reason}"),
                    _ => {}
                }
            }
        })
        .await
        .unwrap();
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
            tab: clast_browser_sdk::Tab(tab.0.clone()),
            slot: slot.clone(),
            stop: stopped,
            drive: inputs,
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
                    Update::PersonalPage(_, info) => {
                        assert_eq!(info.url, page.as_str());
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
            }))
            .unwrap();
        let followed = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                match received.recv().await.unwrap() {
                    Update::PersonalPage(_, info) if info.url.ends_with("#next") => {
                        assert!(info.can_go_back);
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
