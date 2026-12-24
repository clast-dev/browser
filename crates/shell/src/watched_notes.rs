//! Notes on a watched agent tab (#352): a second [`Session`], in the agent's
//! workspace, through an app grant of its own that ends with the watch.
//!
//! While the person picks or writes, this connection drives the tab: the
//! picker gets their pointer, the page none of it, and the agents wait. The
//! tab goes back as soon as no pick and no target is left.

use std::time::{Duration, Instant};

use clast_browser_sdk::{
    DriveInput, Endpoint, Error, ErrorBody, ErrorCode, Event, JoinGrant, JoinRole, Result, Tab,
};
use tokio::sync::mpsc;

use crate::watched_input::merge;
use crate::{Action, ActionError, Frame, NotesAction, Session, SessionEvent};

/// The grant's name, in `sessions grants` and the journal.
const GRANT_NAME: &str = "Clast Browser notes";

/// How long a click may take to end its pick. Until then a second one is
/// dropped: the picker is gone, so the page would get it.
const PICK_ENDS_WITHIN: Duration = Duration::from_secs(1);

pub enum Command {
    Act(NotesAction),
    /// The person's pointer over the page while they annotate.
    Input(DriveInput),
}

pub struct Update {
    pub frame: Frame,
    pub error: Option<String>,
    pub done: Done,
}

/// The request an [`Update`] answers, where the window waits for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Done {
    /// None, or one the window does not wait for.
    Other,
    Annotate,
    /// An edit, a reply or a follow-up.
    Edit,
    /// All of them: the connection is lost.
    Ended,
}

impl Done {
    fn of(work: &Work) -> Self {
        match work {
            Work::Command(Command::Act(NotesAction::Annotate(_))) => Self::Annotate,
            Work::Command(Command::Act(
                NotesAction::Edit { .. } | NotesAction::Reply { .. } | NotesAction::FollowUp { .. },
            )) => Self::Edit,
            _ => Self::Other,
        }
    }
}

/// Serves `commands` for `tab` of the headless session `workspace` until
/// they end, sending each change as `wrap` has it.
pub async fn run<T: Send>(
    endpoint: Endpoint,
    workspace: String,
    tab: Tab,
    mut commands: mpsc::UnboundedReceiver<Command>,
    updates: mpsc::Sender<T>,
    wrap: impl Fn(Update) -> T + Send + Sync,
) {
    let send = async |frame, error, done| {
        let update = Update { frame, error, done };
        updates.send(wrap(update)).await.is_ok()
    };
    let grant = match join(&endpoint, &workspace).await {
        Ok(grant) => grant,
        Err(error) => {
            send(Frame::default(), Some(error.to_string()), Done::Ended).await;
            return;
        }
    };
    let app = Endpoint {
        token: None,
        host_token: Some(grant.token),
        ..endpoint.clone()
    };
    let served = async {
        let mut notes = Annotator::connect(&app, &workspace, tab).await?;
        if !send(notes.session.frame(), None, Done::Other).await {
            return Ok(());
        }
        loop {
            let work = tokio::select! {
                command = commands.recv() => match command {
                    Some(command) => coalesce(command, &mut commands),
                    // The window is done with the tab.
                    None => return Ok(()),
                },
                event = notes.session.recv() => vec![Work::Event(event?)],
            };
            for work in work {
                let done = Done::of(&work);
                let input = matches!(work, Work::Command(Command::Input(_)));
                let error = notes.work(work).await?;
                // A pointer move alone changes nothing the window draws.
                if input && error.is_none() {
                    continue;
                }
                if !send(notes.session.frame(), error, done).await {
                    return Ok(());
                }
            }
        }
    }
    .await;
    // Ends the connections too, and with them a pick and the hold on the tab.
    let revoked = async {
        let mut owner = endpoint.driver().await?;
        let session = Some(workspace.as_str());
        owner.browser().revoke_grant(session, &grant.grant).await
    };
    let _: Result<()> = revoked.await;
    if let Err(error) = served {
        let error: Error = error;
        send(Frame::default(), Some(error.to_string()), Done::Ended).await;
    }
}

async fn join(endpoint: &Endpoint, workspace: &str) -> Result<JoinGrant> {
    let mut owner = endpoint.driver().await?;
    let owner = owner.browser();
    owner
        .issue_grant(workspace, GRANT_NAME, JoinRole::App)
        .await
}

enum Work {
    Command(Command),
    Event(SessionEvent),
}

/// The first command with those queued behind it: pointer moves that piled
/// up while a round trip ran cost one more.
fn coalesce(first: Command, queued: &mut mpsc::UnboundedReceiver<Command>) -> Vec<Work> {
    let mut batch = vec![first];
    while let Ok(next) = queued.try_recv() {
        let next = match (batch.last_mut(), next) {
            (Some(Command::Input(last)), Command::Input(next)) => match merge(last, next) {
                Some(next) => Command::Input(next),
                None => continue,
            },
            (_, next) => next,
        };
        batch.push(next);
    }
    batch.into_iter().map(Work::Command).collect()
}

/// What the person is told of a call the service refused; any other error
/// ends the connection.
fn refusal(result: Result<()>) -> Result<Option<String>> {
    match result {
        Ok(()) => Ok(None),
        Err(Error::Service(body)) => Ok(Some(body.message)),
        Err(error @ Error::DialogOpened(_)) => Ok(Some(error.to_string())),
        Err(error) => Err(error),
    }
}

struct Annotator {
    session: Session,
    workspace: String,
    tab: Tab,
    driving: bool,
    /// A click whose pick has not ended yet.
    clicked: Option<Instant>,
}

impl Annotator {
    async fn connect(app: &Endpoint, workspace: &str, tab: Tab) -> Result<Self> {
        let mut session = Session::connect(app).await?;
        session.tabs.select_now(&tab);
        session.schedule_markers();
        Ok(Self {
            session,
            workspace: workspace.to_owned(),
            tab,
            driving: false,
            clicked: None,
        })
    }

    /// Returns what the service refused, for the person. An error means that
    /// the connection is lost.
    async fn work(&mut self, work: Work) -> Result<Option<String>> {
        let done = match work {
            Work::Command(Command::Act(action)) => self.act(action).await,
            Work::Command(Command::Input(input)) => self.input(input).await,
            Work::Event(SessionEvent::Browser(event)) => self.apply(&event).await,
            Work::Event(_) => Ok(()),
        };
        let handed_back = refusal(self.settle().await)?;
        Ok(refusal(done)?.or(handed_back))
    }

    async fn act(&mut self, action: NotesAction) -> Result<()> {
        if matches!(action, NotesAction::Annotate(_)) && !self.driving {
            // Cancelling a composition nobody started does nothing in the
            // page, and takes the tab.
            let take = DriveInput::Compose {
                text: String::new(),
                selection: None,
            };
            self.drive(take).await.map_err(|error| match error {
                Error::Service(body) if body.code == ErrorCode::Busy => {
                    let message = "Hand back the other tab you control, then annotate.".into();
                    Error::Service(ErrorBody { message, ..body })
                }
                error => error,
            })?;
            self.driving = true;
        }
        match self.session.act(Action::Notes(action)).await {
            Err(ActionError::Sdk(error)) => Err(error),
            // Only an address is refused so, and no note action has one.
            Ok(()) | Err(ActionError::InvalidAddress) => Ok(()),
        }
    }

    async fn apply(&mut self, event: &Event) -> Result<()> {
        if let Event::Picked { tab, .. } | Event::PickCancelled { tab } = event
            && *tab == self.tab.0
        {
            self.clicked = None;
        }
        self.session.apply_event(event).await
    }

    async fn input(&mut self, input: DriveInput) -> Result<()> {
        if !self.driving {
            return Ok(());
        }
        match input {
            DriveInput::Move { x, y, .. } => {
                let browser = self.session.tabs.requests().browser();
                browser
                    .drive_hover(&self.workspace, &self.tab, [x, y])
                    .await
                    .map(drop)
            }
            DriveInput::Click { .. } => {
                let ending = |at: Instant| at.elapsed() < PICK_ENDS_WITHIN;
                if self.clicked.is_some_and(ending) || !self.session.notes.picking(&self.tab) {
                    return Ok(());
                }
                self.clicked = Some(Instant::now());
                self.drive(input).await
            }
            input => self.drive(input).await,
        }
    }

    async fn drive(&mut self, input: DriveInput) -> Result<()> {
        let browser = self.session.tabs.requests().browser();
        browser.drive(&self.workspace, &self.tab, input).await
    }

    /// Hands the tab back once the person neither picks nor writes.
    async fn settle(&mut self) -> Result<()> {
        if !self.driving || self.session.notes.picker(&self.tab).is_some() {
            return Ok(());
        }
        self.driving = false;
        self.clicked = None;
        let browser = self.session.tabs.requests().browser();
        browser.drive_end(&self.workspace, &self.tab).await
    }
}
