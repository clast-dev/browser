//! A tab of the service, for [`run`](super::run): its watch stream and an
//! owner connection that drives it.

use std::time::Duration;

use clast_browser_sdk::{
    AnyEndpoint, Client, DialogKind, DriveInput, Error, ErrorCode, NetworkFilter, NetworkRequest,
    Press, Tab, Watch, WatchFrame, WatchedDialogState,
};
use tokio::time::{Instant, timeout};

use super::{DIALOG_POLL, Drive, DriveError, Frame, Frames, Reach, Sent};
use crate::watched_input::{
    BROWSER_AWAY, BROWSER_ENDED, BROWSER_SILENT, CONNECTION_LOST, INPUT_TIMED_OUT, SERVICE_STOPPED,
    connection_message, ended_message,
};

/// How often a driver looks whether its connection still is one.
const LOST_POLL: Duration = Duration::from_millis(500);
/// How soon a driver asks again for a tab that is not free yet.
const TAKE_RETRY: Duration = Duration::from_millis(50);

/// How long a server that could not be reached is left alone. Each try
/// starts an `ssh`.
const REACH_AGAIN: Duration = Duration::from_secs(5);

/// The service's stream of the tab's viewport, connected on the first
/// frame asked for.
pub struct Watched {
    endpoint: AnyEndpoint,
    session: String,
    tab: Tab,
    watch: Option<Watch>,
    waits_for_dialogs: bool,
}

impl Watched {
    pub fn new(endpoint: impl Into<AnyEndpoint>, session: String, tab: Tab) -> Self {
        Self {
            endpoint: endpoint.into(),
            session,
            tab,
            watch: None,
            waits_for_dialogs: false,
        }
    }

    /// For a window that shows the tab's dialogs ([`DialogDriver`]): a
    /// browser cannot take a first frame while a dialog blocks the page,
    /// so the watch waits until the person or an agent answered it.
    pub fn waiting_for_dialogs(mut self) -> Self {
        self.waits_for_dialogs = true;
        self
    }

    /// The next frame as the service sent it, or why there will be none.
    pub async fn shot(&mut self) -> Result<WatchFrame, String> {
        let watch = loop {
            if let Some(watch) = &mut self.watch {
                break watch;
            }
            match self.endpoint.watch(&self.session, &self.tab).await {
                Ok(watch) => self.watch = Some(watch),
                Err(error) if self.waits_for_dialogs && is_dialog_open(&error) => {
                    tokio::time::sleep(DIALOG_POLL).await;
                }
                Err(error) => return Err(ended_message(&error)),
            }
        };
        match watch.next().await {
            Ok(Some(shot)) => Ok(shot),
            Ok(None) => Err(SERVICE_STOPPED.into()),
            Err(error) => Err(ended_message(&error)),
        }
    }
}

impl Frames for Watched {
    async fn next(&mut self) -> Result<Frame, String> {
        let shot = self.shot().await?;
        Ok(Frame {
            image: shot.image.into(),
            css_size: shot.css_size,
            url: shot.url,
        })
    }
}

fn is_dialog_open(error: &Error) -> bool {
    error.code() == Some(ErrorCode::DialogOpen)
}

/// Sends `input` over `client` and says what it did in the page.
async fn sent(
    client: &mut Client,
    session: &str,
    tab: &Tab,
    input: DriveInput,
    press: Press,
) -> Result<Sent, Error> {
    Ok(match input {
        DriveInput::Move {
            x,
            y,
            pressed: false,
        } => Sent::Cursor(client.browser().drive_hover(session, tab, [x, y]).await?),
        pick @ (DriveInput::Choose { .. } | DriveInput::Color { .. }) => {
            client.browser().drive(session, tab, pick).await?;
            Sent::Done
        }
        input => {
            let space = matches!(&input, DriveInput::Key { key } if is_space(key));
            let popup = match client
                .browser()
                .drive_press(session, tab, input, press)
                .await
            {
                // A service from before the key refuses it. It can still
                // type the space.
                Err(Error::Rejected(body) | Error::Service(body))
                    if space && body.code == ErrorCode::BadRequest =>
                {
                    let text = DriveInput::Text { text: " ".into() };
                    client.browser().drive_popups(session, tab, text).await?
                }
                popup => popup?,
            };
            popup.map_or(Sent::Done, Sent::Popup)
        }
    })
}

fn is_space(key: &str) -> bool {
    matches!(key, "Space" | "Shift+Space")
}

fn cancel_composition() -> DriveInput {
    DriveInput::Compose {
        text: String::new(),
        selection: None,
    }
}

/// Drives the tab for the person through an owner connection of its own,
/// opened by the first input: closing it hands the tab back.
pub struct Driver {
    endpoint: AnyEndpoint,
    session: String,
    tab: Tab,
    client: Option<Client>,
}

impl Driver {
    pub fn new(endpoint: impl Into<AnyEndpoint>, session: String, tab: Tab) -> Self {
        Self {
            endpoint: endpoint.into(),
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
        sent(client, &self.session, &self.tab, input, Press::default()).await
    }
}

impl Drive for Driver {
    fn driving(&self) -> bool {
        self.client.is_some()
    }

    async fn lost(&self) -> String {
        let connection = self.client.as_ref().and_then(Client::multiplex);
        let Some(connection) = connection else {
            return std::future::pending().await;
        };
        while !connection.is_lost() {
            tokio::time::sleep(LOST_POLL).await;
        }
        CONNECTION_LOST.into()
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
            .browser()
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
            .browser()
            .drive(&self.session, &self.tab, paste)
            .await
            .map_err(refused)
    }

    async fn cancel_composition(&mut self) {
        if let Some(client) = &mut self.client {
            let cancel = cancel_composition();
            let _ = client
                .browser()
                .drive(&self.session, &self.tab, cancel)
                .await;
        }
    }

    async fn set_density(&mut self, scale: f64) -> bool {
        let change = DriveInput::Scale { scale };
        match &mut self.client {
            Some(client) => client
                .browser()
                .drive(&self.session, &self.tab, change)
                .await
                .is_ok(),
            None => false,
        }
    }

    async fn hand_back(&mut self) -> Result<(), DriveError> {
        if let Some(mut client) = self.client.take() {
            let _ = client.browser().drive_end(&self.session, &self.tab).await;
        }
        Ok(())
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
        Some(ErrorCode::HostUnavailable) => BROWSER_SILENT.into(),
        Some(ErrorCode::HostGone) => BROWSER_ENDED.into(),
        _ => connection_message(error).map_or_else(
            || format!("Your input did not reach the tab: {error}"),
            str::to_owned,
        ),
    }
}

/// Drives the tab for a window that shows its dialogs and asks for the
/// tab ([`Command::TakeControl`](super::Command)). It is not a mode of
/// [`Driver`], because its connection is not the hold on the tab: it
/// reads the tab's dialog before the person takes the tab and after they
/// gave it back, so it stays open through a hand back, and whether the
/// person drives is what the service last said.
///
/// Every call the person waits for has a time limit. A call that fails or
/// runs out of time drops the connection, which hands the tab back.
///
/// On a server it reads over the connection that calls and watches share,
/// and has one of its own only while the person drives.
pub struct DialogDriver {
    endpoint: AnyEndpoint,
    session: String,
    tab: Tab,
    client: Option<Client>,
    /// Closing `client` hands the tab back.
    owns_client: bool,
    /// Why the server could not be reached, and until when that is taken to
    /// be so.
    unreached: Option<(Instant, DriveError)>,
    /// How long [`Drive::take`] asks again while someone else has the tab.
    takes_within: Duration,
    driving: bool,
    /// The open dialog, as the service last said.
    dialog: Option<u64>,
    opening: bool,
    right_click: bool,
    middle_click: bool,
    /// The service is from before watched dialogs: it is not asked again.
    legacy: bool,
}

const DIALOG_OPEN: &str = "A page dialog is open. Update the browser service to answer it here.";

impl DialogDriver {
    pub fn new(endpoint: impl Into<AnyEndpoint>, session: String, tab: Tab) -> Self {
        Self {
            endpoint: endpoint.into(),
            session,
            tab,
            client: None,
            owns_client: false,
            unreached: None,
            takes_within: Duration::ZERO,
            driving: false,
            dialog: None,
            opening: false,
            right_click: false,
            middle_click: false,
            legacy: false,
        }
    }

    /// For a tab that only this window drives. It can show the tab again while
    /// its last connection to it still closes.
    pub fn taking_within(mut self, within: Duration) -> Self {
        self.takes_within = within;
        self
    }

    async fn connect(&mut self, to_drive: bool) -> Result<&mut Client, Error> {
        if to_drive && !self.owns_client {
            self.client = None;
        }
        if self.client.is_none() {
            let (client, owned) = match &self.endpoint {
                AnyEndpoint::Remote(server) if !to_drive => (server.for_person().await?, false),
                endpoint => (endpoint.driver().await?, true),
            };
            self.client = Some(client);
            self.owns_client = owned;
        }
        self.unreached = None;
        Ok(self.client.as_mut().expect("connected above"))
    }

    /// Connects to a server to read, unless it just could not be reached.
    /// Signing in takes longer than a read may, and has its own limit.
    async fn reach(&mut self) -> Result<(), DriveError> {
        if self.client.is_some() || matches!(self.endpoint, AnyEndpoint::Local(_)) {
            return Ok(());
        }
        let now = Instant::now();
        if let Some((until, error)) = &self.unreached
            && now < *until
        {
            return Err(error.clone());
        }
        let connected = self.connect(false).await.map(drop);
        connected.map_err(|error| {
            let error = self.refused(error);
            self.unreached = Some((Instant::now() + REACH_AGAIN, error.clone()));
            error
        })
    }

    /// How long the service may take to say what the tab shows. The end of a
    /// connection to a server is told by its own limit.
    fn reads_within(&self) -> Duration {
        match self.endpoint {
            AnyEndpoint::Local(_) => Duration::from_secs(3),
            AnyEndpoint::Remote(_) => Duration::from_secs(30),
        }
    }

    fn see(&mut self, watched: WatchedDialogState) -> WatchedDialogState {
        self.driving = watched.driving;
        self.right_click = watched.right_click;
        self.middle_click = watched.middle_click;
        self.opening = watched.driving && watched.opening && watched.dialog.is_none();
        self.dialog = watched.dialog.as_ref().map(|open| open.id);
        watched
    }

    /// A dialog in the way is no failure: the window shows it, once the
    /// service is asked what the tab shows.
    fn refused(&self, error: Error) -> DriveError {
        let message = connection_message(&error).map_or_else(|| error.to_string(), str::to_owned);
        match error.code() {
            Some(ErrorCode::DialogOpen) => {
                DriveError::Dialog(self.legacy.then(|| DIALOG_OPEN.into()))
            }
            Some(ErrorCode::NotInteractable) => DriveError::NotInteractable(message),
            Some(ErrorCode::HostUnavailable) => DriveError::Failed(BROWSER_SILENT.into()),
            Some(ErrorCode::Timeout) => DriveError::Failed(INPUT_TIMED_OUT.into()),
            Some(ErrorCode::HostGone) => DriveError::Failed(BROWSER_ENDED.into()),
            _ => DriveError::Failed(message),
        }
    }
}

impl Drive for DialogDriver {
    fn driving(&self) -> bool {
        self.driving
    }

    fn taken_by_input(&self) -> bool {
        false
    }

    fn reach(&self) -> Reach {
        match (self.dialog, self.opening) {
            (Some(_), _) => Reach::Blocked,
            (None, true) => Reach::Opening,
            (None, false) => Reach::Open,
        }
    }

    async fn take(&mut self) -> Result<(), DriveError> {
        let taken = async {
            let (session, tab) = (self.session.clone(), self.tab.clone());
            let (asked, within) = (Instant::now(), self.takes_within);
            let client = self.connect(true).await?;
            loop {
                // The browser treats a cancel with no composition as a no-op.
                // The first drive takes the tab without a page click or key.
                let take = cancel_composition();
                match client.browser().drive(&session, &tab, take).await {
                    Err(error)
                        if error.code() == Some(ErrorCode::UnderHumanControl)
                            && asked.elapsed() < within =>
                    {
                        tokio::time::sleep(TAKE_RETRY).await;
                    }
                    taken => return taken,
                }
            }
        };
        match timeout(Duration::from_secs(30), taken).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => return Err(self.refused(error)),
            Err(_) => {
                return Err(DriveError::Failed(
                    "Taking control of the tab timed out.".into(),
                ));
            }
        }
        self.driving = true;
        Ok(())
    }

    async fn send(&mut self, input: DriveInput) -> Result<Sent, DriveError> {
        self.send_press(input, Press::default()).await
    }

    async fn send_press(&mut self, input: DriveInput, press: Press) -> Result<Sent, DriveError> {
        let unknown = match press.middle {
            true => !self.middle_click,
            false => matches!(input, DriveInput::RightClick { .. }) && !self.right_click,
        };
        if unknown {
            return Ok(Sent::Unsupported);
        }
        let Some(client) = &mut self.client else {
            return Ok(Sent::Done);
        };
        let sent = sent(client, &self.session, &self.tab, input, press).await;
        sent.map_err(|error| self.refused(error))
    }

    async fn load(&mut self, input: DriveInput) -> Result<(), DriveError> {
        let Some(client) = &mut self.client else {
            return Ok(());
        };
        let loaded = client
            .browser()
            .drive(&self.session, &self.tab, input.clone())
            .await;
        loaded.map_err(|error| match &error {
            error if error.code() == Some(ErrorCode::NavigationFailed) => {
                DriveError::NavigationFailed(load_failure(&input, error))
            }
            // A service from before the address bar does not know its input.
            Error::Rejected(body) if body.code == ErrorCode::BadRequest => {
                DriveError::Failed("Update the browser service to use the address bar.".into())
            }
            _ => self.refused(error),
        })
    }

    async fn copy(&mut self, cut: bool) -> Result<String, DriveError> {
        let Some(client) = &mut self.client else {
            return Ok(String::new());
        };
        let copied = client
            .browser()
            .drive_copy(&self.session, &self.tab, cut)
            .await;
        copied.map_err(|error| self.refused(error))
    }

    async fn paste(&mut self, text: String) -> Result<(), DriveError> {
        let Some(client) = &mut self.client else {
            return Ok(());
        };
        let paste = DriveInput::Paste { text };
        let pasted = client
            .browser()
            .drive(&self.session, &self.tab, paste)
            .await;
        pasted.map_err(|error| self.refused(error))
    }

    async fn cancel_composition(&mut self) {
        if let Some(client) = &mut self.client {
            let cancel = cancel_composition();
            let _ = client
                .browser()
                .drive(&self.session, &self.tab, cancel)
                .await;
        }
    }

    fn polls(&self) -> bool {
        !self.legacy
    }

    async fn watched(&mut self, poll: bool) -> Result<Option<WatchedDialogState>, DriveError> {
        if self.legacy {
            return Ok(None);
        }
        let (session, tab) = (self.session.clone(), self.tab.clone());
        let within = self.reads_within();
        if !poll {
            // After a command: over the connection it used, if it left one.
            let Some(client) = &mut self.client else {
                return Ok(None);
            };
            let read = timeout(within, client.browser().watched_dialog(&session, &tab));
            return match read.await {
                Ok(Ok(watched)) => Ok(Some(self.see(watched))),
                _ => Err(DriveError::Failed("Could not read the page dialog.".into())),
            };
        }
        self.reach().await?;
        let read = async {
            let client = self.connect(false).await?;
            client.browser().watched_dialog(&session, &tab).await
        };
        match timeout(within, read).await {
            Ok(Ok(watched)) => Ok(Some(self.see(watched))),
            Ok(Err(error)) if error.code() == Some(ErrorCode::Unsupported) => {
                self.legacy = true;
                let update = "Update the browser service to show dialogs in the watched tab.";
                Err(DriveError::Failed(update.into()))
            }
            Ok(Err(error)) if error.code() == Some(ErrorCode::HostUnavailable) => {
                Err(DriveError::Failed(BROWSER_AWAY.into()))
            }
            Ok(Err(error)) => Err(self.refused(error)),
            Err(_) => Err(DriveError::Failed(
                "Could not read the page dialog in time.".into(),
            )),
        }
    }

    async fn answer(
        &mut self,
        id: u64,
        accept: bool,
        text: Option<String>,
    ) -> Result<Option<WatchedDialogState>, DriveError> {
        if !self.driving || self.dialog != Some(id) {
            return Ok(None);
        }
        let Some(client) = &mut self.client else {
            return Ok(None);
        };
        let answered =
            client
                .browser()
                .answer_watched_dialog(&self.session, &self.tab, id, accept, text);
        let answered = timeout(Duration::from_secs(10), answered).await;
        match answered {
            Ok(Ok(watched)) => Ok(Some(self.see(watched))),
            // Another dialog, or none: the window shows what is there now.
            Ok(Err(error))
                if matches!(
                    error.code(),
                    Some(ErrorCode::DialogOpen | ErrorCode::NoDialog)
                ) =>
            {
                Err(DriveError::Dialog(self.legacy.then(|| DIALOG_OPEN.into())))
            }
            Ok(Err(_)) => Err(DriveError::Failed(
                "Could not answer the page dialog.".into(),
            )),
            Err(_) => Err(DriveError::Failed(
                "Answering the page dialog timed out.".into(),
            )),
        }
    }

    async fn hand_back(&mut self) -> Result<(), DriveError> {
        if let Some(client) = self.client.as_mut().filter(|_| self.driving) {
            let ended = timeout(
                Duration::from_secs(10),
                client.browser().drive_end(&self.session, &self.tab),
            );
            match ended.await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => return Err(self.refused(error)),
                Err(_) => {
                    return Err(DriveError::Failed("Handing the tab back timed out.".into()));
                }
            }
            if matches!(self.endpoint, AnyEndpoint::Remote(_)) {
                self.client = None;
            }
        }
        self.driving = false;
        self.opening = false;
        Ok(())
    }

    fn hang_up(&mut self) {
        self.client = None;
        self.driving = false;
        self.dialog = None;
        self.opening = false;
    }
}

/// Why `input` did not leave the page, for the person.
fn load_failure(input: &DriveInput, error: &Error) -> String {
    let url = match input {
        DriveInput::Back => return "There is no earlier page.".into(),
        DriveInput::Forward => return "There is no later page.".into(),
        DriveInput::Navigate { url } => url,
        _ => return error.to_string(),
    };
    let reason = match error {
        Error::Service(body) => body.message.rsplit(": ").next().unwrap_or_default(),
        _ => "",
    };
    no_page(url, reason)
}

/// Why `tab` has no page of `url`, where it went last, whoever sent it there:
/// in the words of a driver that did. `None` when the browser does not tell.
pub async fn failed_load(
    client: &mut Client,
    tab: &Tab,
    url: &str,
) -> Result<Option<String>, Error> {
    let documents = NetworkFilter {
        resource_type: Some("document"),
        ..NetworkFilter::default()
    };
    let log = client.inspect().network(tab, documents).await?;
    let failure = failure_of(&log.requests, url);
    Ok(failure.map(|(url, reason)| no_page(url, reason)))
}

/// How the last load of `url` failed, and at which address.
fn failure_of<'a>(requests: &'a [NetworkRequest], url: &str) -> Option<(&'a str, &'a str)> {
    let failed = |request: &'a NetworkRequest| {
        let reason = match request.failure.as_deref() {
            // An error without a page of its own.
            None if request.status >= Some(400) => "net::ERR_HTTP_RESPONSE_CODE_FAILURE",
            // The tab stays where it is then.
            Some("net::ERR_ABORTED") | None => return None,
            Some(reason) => reason,
        };
        Some((request.url.as_str(), reason))
    };
    // By its server: the log hides credentials in the rest of an address. A
    // frame of the page before can load from there, too, and fails alike.
    let server = |url: &str| url::Url::parse(url).ok().map(|url| url.origin());
    let to = server(url);
    let asked = |request: &&NetworkRequest| server(&request.url) == to;
    let mut newest = requests.iter().rev().filter(asked);
    newest.find_map(|request| {
        // A redirect goes on as one more request with the same id.
        let mut hops = requests.iter().rev();
        failed(hops.find(|hop| hop.id == request.id)?)
    })
}

fn no_page(url: &str, reason: &str) -> String {
    let host = host(url);
    match reason {
        "net::ERR_NAME_NOT_RESOLVED" => format!("Could not find {host}."),
        "net::ERR_CONNECTION_REFUSED" => format!("{host} refused the connection."),
        "net::ERR_INTERNET_DISCONNECTED" => "There is no internet connection.".into(),
        // A download, or an answer without a page.
        "net::ERR_ABORTED" => format!("{host} did not answer with a page."),
        reason => format!("Could not open {host}: {reason}"),
    }
}

fn host(url: &str) -> String {
    let parsed = url::Url::parse(url).ok();
    parsed
        .as_ref()
        .map(|url| &url[url::Position::BeforeHost..url::Position::AfterPort])
        .filter(|host| !host.is_empty())
        .unwrap_or("the page")
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use clast_browser_sdk::ErrorBody;

    #[test]
    fn a_failed_load_is_told_from_those_of_frames_and_of_earlier_pages() {
        let request = |id: &str, url: &str, status, failure: Option<&str>| NetworkRequest {
            id: id.into(),
            method: "GET".into(),
            url: url.into(),
            resource_type: "Document".into(),
            status,
            mime_type: None,
            failure: failure.map(str::to_owned),
            script: None,
            messages: None,
        };
        let (page, frame) = ("http://a.test/?token=x", "http://frame.test/");
        let (reset, refused) = ("net::ERR_CONNECTION_RESET", "net::ERR_CONNECTION_REFUSED");
        // The log hides the token.
        let hidden = "http://a.test/?token=[redacted]";
        let failed = [
            request("1", hidden, None, Some(reset)),
            request("2", hidden, None, Some(refused)),
            request("3", frame, None, Some(reset)),
            request("4", "http://a.test/frame", Some(200), None),
            request("5", "http://a.test/frame", None, Some("net::ERR_ABORTED")),
            request("6", "https://a.test/", None, Some(reset)),
        ];
        assert_eq!(failure_of(&failed, page), Some((hidden, refused)));
        assert_eq!(failure_of(&failed, "http://other.test/"), None);
        let sent_on = [
            request("2", hidden, Some(302), None),
            request("2", "http://b.test/", None, Some(refused)),
        ];
        let there = Some(("http://b.test/", refused));
        assert_eq!(failure_of(&sent_on, page), there);
        let empty = [
            request("1", hidden, None, Some(refused)),
            request("2", hidden, Some(500), None),
        ];
        let status = Some((hidden, "net::ERR_HTTP_RESPONSE_CODE_FAILURE"));
        assert_eq!(failure_of(&empty, page), status);
        let fine = [request("1", hidden, Some(200), None)];
        assert_eq!(failure_of(&fine, page), None);
    }

    #[test]
    fn a_failed_load_names_the_host_and_the_reason() {
        let failed = |url: &str, error: &str| {
            let error = Error::Service(ErrorBody {
                code: ErrorCode::NavigationFailed,
                message: format!("navigation failed: {url}: {error}"),
            });
            load_failure(&DriveInput::Navigate { url: url.into() }, &error)
        };
        assert_eq!(
            failed("http://nowhere.test/a?b", "net::ERR_NAME_NOT_RESOLVED"),
            "Could not find nowhere.test."
        );
        assert_eq!(
            failed("http://localhost:3000/", "net::ERR_CONNECTION_REFUSED"),
            "localhost:3000 refused the connection."
        );
        assert_eq!(
            failed("https://old.test/", "net::ERR_SSL_PROTOCOL_ERROR"),
            "Could not open old.test: net::ERR_SSL_PROTOCOL_ERROR"
        );
    }
}
