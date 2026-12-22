//! A tab of the service, for [`run`](super::run): its watch stream and an
//! owner connection that drives it.

use clast_browser_sdk::{Client, DialogKind, DriveInput, Endpoint, Error, ErrorCode, Tab, Watch};

use super::{Drive, DriveError, Frame, Frames, Sent};
use crate::watched_input::{SERVICE_STOPPED, connection_message, ended_message};

/// The service's stream of the tab's viewport, connected on the first
/// frame asked for.
pub struct Watched {
    endpoint: Endpoint,
    session: String,
    tab: Tab,
    watch: Option<Watch>,
}

impl Watched {
    pub fn new(endpoint: Endpoint, session: String, tab: Tab) -> Self {
        Self {
            endpoint,
            session,
            tab,
            watch: None,
        }
    }

    async fn shot(&mut self) -> Result<Option<clast_browser_sdk::WatchFrame>, Error> {
        if self.watch.is_none() {
            self.watch = Some(self.endpoint.watch(&self.session, &self.tab).await?);
        }
        let watch = self.watch.as_mut().expect("connected above");
        watch.next().await
    }
}

impl Frames for Watched {
    async fn next(&mut self) -> Result<Frame, String> {
        match self.shot().await {
            Ok(Some(shot)) => Ok(Frame {
                image: shot.image.into(),
                css_size: shot.css_size,
                url: shot.url,
            }),
            Ok(None) => Err(SERVICE_STOPPED.into()),
            Err(error) => Err(ended_message(&error)),
        }
    }
}

/// Drives the tab for the person through an owner connection of its own,
/// opened by the first input: closing it hands the tab back.
pub struct Driver {
    endpoint: Endpoint,
    session: String,
    tab: Tab,
    client: Option<Client>,
}

impl Driver {
    pub fn new(endpoint: Endpoint, session: String, tab: Tab) -> Self {
        Self {
            endpoint,
            session,
            tab,
            client: None,
        }
    }

    async fn sent(&mut self, input: DriveInput) -> Result<Sent, Error> {
        if self.client.is_none() {
            self.client = Some(self.endpoint.driver().await?);
        }
        let client = self.client.as_mut().expect("connected above");
        let (session, tab) = (&self.session, &self.tab);
        Ok(match input {
            DriveInput::Move {
                x,
                y,
                pressed: false,
            } => Sent::Cursor(client.drive_hover(session, tab, [x, y]).await?),
            pick @ (DriveInput::Choose { .. } | DriveInput::Color { .. }) => {
                client.drive(session, tab, pick).await?;
                Sent::Done
            }
            input => client
                .drive_popups(session, tab, input)
                .await?
                .map_or(Sent::Done, Sent::Popup),
        })
    }
}

impl Drive for Driver {
    fn driving(&self) -> bool {
        self.client.is_some()
    }

    async fn send(&mut self, input: DriveInput) -> Result<Sent, DriveError> {
        self.sent(input).await.map_err(refused)
    }

    async fn copy(&mut self, cut: bool) -> Result<String, DriveError> {
        let Some(client) = &mut self.client else {
            return Ok(String::new());
        };
        // A copy that fails loses the tab, whatever the reason.
        client
            .drive_copy(&self.session, &self.tab, cut)
            .await
            .map_err(|error| DriveError::Failed(drive_failed(&error)))
    }

    async fn paste(&mut self, text: String) -> Result<(), DriveError> {
        let Some(client) = &mut self.client else {
            return Ok(());
        };
        let paste = DriveInput::Paste { text };
        client
            .drive(&self.session, &self.tab, paste)
            .await
            .map_err(refused)
    }

    async fn cancel_composition(&mut self) {
        if let Some(client) = &mut self.client {
            let cancel = DriveInput::Compose {
                text: String::new(),
                selection: None,
            };
            let _ = client.drive(&self.session, &self.tab, cancel).await;
        }
    }

    async fn set_density(&mut self, scale: f64) -> bool {
        let change = DriveInput::Scale { scale };
        match &mut self.client {
            Some(client) => client.drive(&self.session, &self.tab, change).await.is_ok(),
            None => false,
        }
    }

    async fn hand_back(&mut self) {
        if let Some(mut client) = self.client.take() {
            let _ = client.drive_end(&self.session, &self.tab).await;
        }
    }

    fn hang_up(&mut self) {
        self.client = None;
    }
}

fn refused(error: Error) -> DriveError {
    let message = drive_failed(&error);
    match error {
        Error::DialogOpened(dialog) => DriveError::Dialog(Some(dialog_notice(dialog.kind))),
        error => match error.code() {
            Some(ErrorCode::NotInteractable) => DriveError::NotInteractable(message),
            Some(ErrorCode::NavigationFailed) => DriveError::NavigationFailed(message),
            _ => DriveError::Failed(message),
        },
    }
}

fn dialog_notice(kind: DialogKind) -> String {
    let kind = match kind {
        DialogKind::Alert => "an alert",
        DialogKind::Confirm => "a confirm dialog",
        DialogKind::Prompt => "a prompt",
        DialogKind::BeforeUnload => "a leave-page dialog",
    };
    format!("The page opened {kind}. Hand the tab back so an agent can answer it.")
}

/// Why the person's input did not reach the tab, for the person.
pub fn drive_failed(error: &Error) -> String {
    match error.code() {
        Some(ErrorCode::UnderHumanControl) => "Someone else controls this tab.".into(),
        Some(ErrorCode::Unsupported) => "This tab's browser cannot be driven from here.".into(),
        _ => connection_message(error).map_or_else(
            || format!("Your input did not reach the tab: {error}"),
            str::to_owned,
        ),
    }
}
