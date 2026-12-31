//! Notes on a watched agent tab (#352): a second [`Session`], in the agent's
//! workspace, through an app grant of its own that ends with the watch.
//!
//! While the person picks or writes, this connection drives the tab: the
//! picker gets their pointer, the page none of it, and the agents wait. The
//! tab goes back as soon as no pick and no target is left.

use std::time::Duration;

use clast_browser_sdk::{
    Capability, DriveInput, Endpoint, Error, ErrorBody, ErrorCode, Event, JoinGrant, JoinRole,
    LocalEndpoint, Result, Tab,
};
use tokio::sync::mpsc;
use tokio::time::{Instant, timeout_at};

use crate::watched_input::merge;
use crate::{Action, ActionError, Frame, NotesAction, PickerState, Session, SessionEvent};

/// The grant's name, in `sessions grants` and the journal.
const GRANT_NAME: &str = "Clast Browser notes";

/// How long an Add waits for the pick of the click before it.
pub(crate) const PICK_WAIT: Duration = Duration::from_secs(2);

/// What a click that a dialog of the page refuses tells the person.
const DIALOG_OPEN: &str =
    "The page opened a dialog. Cancel the pick, so that the agent can answer it.";

/// How long a window that left holds the tab for its outline to go.
const CLEAR_WAIT: Duration = Duration::from_secs(1);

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
    Group,
    Add,
    /// All of them, and the last update.
    Ended,
}

impl Done {
    fn of(work: &Work) -> Self {
        match work {
            Work::Command(Command::Act(action)) if action.picks() => Self::Annotate,
            Work::Command(Command::Act(action)) if action.submits_edit() => Self::Edit,
            Work::Command(Command::Act(action)) if action.changes_group() => Self::Group,
            Work::Command(Command::Act(NotesAction::Queue { .. })) => Self::Add,
            _ => Self::Other,
        }
    }
}

/// Serves `commands` for `tab` of the headless session `workspace` until
/// they end, sending each change as `wrap` has it. A window's `endpoint` is for
/// that session alone.
pub async fn run<T: Send>(
    endpoint: impl Into<LocalEndpoint>,
    workspace: String,
    tab: Tab,
    mut commands: mpsc::UnboundedReceiver<Command>,
    updates: mpsc::Sender<T>,
    wrap: impl Fn(Update) -> T + Send + Sync,
) {
    let endpoint = endpoint.into();
    let send = async |frame, error, done| {
        let update = Update { frame, error, done };
        updates.send(wrap(update)).await.is_ok()
    };
    let grant = match join(&endpoint, &workspace).await {
        Ok(grant) => grant,
        Err(error) => {
            commands.close();
            send(Frame::default(), Some(error.to_string()), Done::Ended).await;
            return;
        }
    };
    let app = Endpoint {
        token: None,
        host_token: Some(grant.token),
        ..endpoint.endpoint().clone()
    };
    let served = async {
        let mut notes = Annotator::connect(&app, &workspace, tab).await?;
        let served = async {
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
                    let moved = std::mem::take(&mut notes.moved);
                    if input && error.is_none() && !moved {
                        continue;
                    }
                    if !send(notes.session.frame(), error, done).await {
                        return Ok(());
                    }
                }
            }
        }
        .await;
        // The tab stays held until this ends.
        let cleared = notes.session.clear_outline(&notes.tab);
        let _ = tokio::time::timeout(CLEAR_WAIT, cleared).await;
        served
    }
    .await;
    let served: Result<()> = served;
    let lost = served.err().map(|error| error.to_string());
    // Whatever the window sends from now on starts another run. `Ended`
    // answers what is still queued.
    commands.close();
    send(Frame::default(), lost, Done::Ended).await;
    // Ends the connections too, and with them a pick and the hold on the tab.
    let revoked = async {
        let mut owner = endpoint.driver().await?;
        let session = Some(workspace.as_str());
        owner.browser().revoke_grant(session, &grant.grant).await
    };
    let _: Result<()> = revoked.await;
}

async fn join(endpoint: &LocalEndpoint, workspace: &str) -> Result<JoinGrant> {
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
    /// The connection may hold the tab.
    driving: bool,
    /// The browser takes Shift-clicks and keys in a pick, as it last said.
    extends: bool,
    /// A click or Enter whose pick has not ended yet. Later clicks and keys
    /// are dropped until the picker restarts, so the page never gets them.
    clicked: bool,
    /// An Add waited in vain for the pick of that click.
    waited: bool,
    /// A scroll moved the target since the window last heard.
    moved: bool,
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
            extends: false,
            clicked: false,
            waited: false,
            moved: false,
        })
    }

    /// Returns what the service refused, for the person. An error means that
    /// the connection is lost.
    async fn work(&mut self, work: Work) -> Result<Option<String>> {
        let done = match work {
            Work::Command(Command::Act(action)) => self.act(action).await,
            Work::Command(Command::Input(input)) => {
                let chooses = chooses_target(&input);
                match self.input(input).await {
                    // The refusal is written for an agent. A click that does
                    // nothing says why, and a move or a scroll does not.
                    Err(error) if error.code() == Some(ErrorCode::DialogOpen) => match chooses {
                        true => Err(Error::Service(ErrorBody {
                            code: ErrorCode::DialogOpen,
                            message: DIALOG_OPEN.into(),
                        })),
                        false => Ok(()),
                    },
                    driven => driven,
                }
            }
            Work::Event(SessionEvent::Browser(event)) => self.apply(&event).await,
            Work::Event(_) => Ok(()),
        };
        // The notes stay on the watched tab, whatever a note or an agent
        // selected.
        let active = self.session.tabs().active().map(|open| &open.tab);
        if active != Some(&self.tab) && self.session.tabs.select_now(&self.tab) {
            self.session.schedule_markers();
        }
        self.settle().await?;
        refusal(done)
    }

    async fn act(&mut self, action: NotesAction) -> Result<()> {
        if action.picks() && !self.driving {
            // A host that attached since may be older or newer.
            let capabilities = self.session.tabs.requests().workspace_capabilities().await;
            self.extends = match capabilities {
                Ok(can) => can.capabilities.contains(&Capability::PickExtend),
                Err(Error::Service(_)) => false,
                Err(error) => return Err(error),
            };
            // Cancelling a composition nobody started does nothing in the
            // page, and takes the tab.
            let take = DriveInput::Compose {
                text: String::new(),
                selection: None,
            };
            // The service takes the tab before the input runs, so a failure
            // may leave it held.
            self.driving = true;
            self.clicked = false;
            self.drive(take).await.map_err(|error| match error {
                Error::Service(body) if body.code == ErrorCode::Busy => {
                    let message = "Hand back the other tab you control, then annotate.".into();
                    Error::Service(ErrorBody { message, ..body })
                }
                error => error,
            })?;
        }
        let adds = matches!(action, NotesAction::Queue { .. });
        if adds && self.clicked && !self.waited {
            self.await_pick().await?;
        }
        let picked = matches!(
            self.session.notes.picker(&self.tab),
            Some(PickerState::Picked { .. })
        );
        if adds && !picked {
            return Err(Error::Service(ErrorBody {
                code: ErrorCode::StaleRef,
                message: "The page changed before the note was added.".into(),
            }));
        }
        match self.session.act(Action::Notes(action)).await {
            // The target goes once the draft exists. Ending the pick after
            // that may still fail.
            Err(_) if adds && self.session.notes.picker(&self.tab).is_none() => Ok(()),
            Err(ActionError::Sdk(error)) => Err(error),
            // Only what a tab should do is refused so, which no note action
            // asks for.
            Ok(()) | Err(ActionError::InvalidAddress | ActionError::Unsupported(_)) => Ok(()),
        }
    }

    /// Waits for what the person's last click picks: the note belongs there,
    /// not on the element before. A pick that is late still counts, so
    /// `clicked` stays set. A service older than #981 has none for a disabled
    /// button or a frame: another Add takes the element the window still shows.
    async fn await_pick(&mut self) -> Result<()> {
        let deadline = Instant::now() + PICK_WAIT;
        while self.clicked && self.session.notes.picker(&self.tab).is_some() {
            let Ok(event) = timeout_at(deadline, self.session.recv()).await else {
                self.waited = true;
                let message = "Your last click has not picked an element. Add again to keep the note where it is, or cancel it.";
                return Err(Error::Service(ErrorBody {
                    code: ErrorCode::Busy,
                    message: message.into(),
                }));
            };
            if let SessionEvent::Browser(event) = event? {
                self.apply(&event).await?;
            }
        }
        Ok(())
    }

    async fn apply(&mut self, event: &Event) -> Result<()> {
        // This starts the pick again, before any later click is read.
        self.session.apply_event(event).await?;
        match event {
            Event::Picked { tab, .. } | Event::PickCancelled { tab } if *tab == self.tab.0 => {
                self.clicked = false;
            }
            _ => {}
        }
        Ok(())
    }

    async fn input(&mut self, input: DriveInput) -> Result<()> {
        let chooses = chooses_target(&input);
        if !self.driving
            || (chooses || matches!(input, DriveInput::Key { .. }))
                && (self.clicked || !self.session.notes.picking(&self.tab))
        {
            return Ok(());
        }
        let input = match self.extends {
            true => input,
            false => match plain(input) {
                Some(input) => input,
                None => return Ok(()),
            },
        };
        match input {
            // A reply's picture of what was clicked is still to be taken, and
            // what a hover shows would go.
            DriveInput::Move { .. } | DriveInput::Wheel { .. }
                if self.clicked && self.session.notes.repicks(&self.tab.0) =>
            {
                Ok(())
            }
            DriveInput::Move { x, y, .. } => {
                let browser = self.session.tabs.requests().browser();
                browser
                    .drive_hover(&self.workspace, &self.tab, [x, y])
                    .await
                    .map(drop)
            }
            input if chooses => {
                self.clicked = true;
                self.waited = false;
                self.session.notes.clicked(&self.tab);
                let driven = self.drive(input).await;
                // Refused, it never ran and picks nothing. After any other
                // failure, or a dialog that opened meanwhile, it still may.
                if let Err(Error::Service(body)) = &driven
                    && matches!(body.code, ErrorCode::DialogOpen | ErrorCode::BadRequest)
                {
                    self.clicked = false;
                }
                driven
            }
            DriveInput::Wheel { .. } => {
                self.moved |= self.session.notes.scrolled(&self.tab);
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
        let browser = self.session.tabs.requests().browser();
        match browser.drive_end(&self.workspace, &self.tab).await {
            Err(error)
                if !matches!(
                    error.code(),
                    // Not this connection's to hold any more.
                    Some(
                        ErrorCode::UnderHumanControl | ErrorCode::UnknownTab | ErrorCode::TabClosed
                    )
                ) =>
            {
                // Hanging up is what still frees the tab.
                Err(Error::Protocol(format!(
                    "the tab was not handed back: {error}"
                )))
            }
            _ => {
                self.driving = false;
                // A sync that ran meanwhile lost its refs with the tab, and
                // took each note's element for missing.
                self.session.schedule_markers();
                Ok(())
            }
        }
    }
}

/// `input` as a browser without [`Capability::PickExtend`] may get it: a
/// plain click, and no key, which it would hand to the page.
fn plain(input: DriveInput) -> Option<DriveInput> {
    match input {
        DriveInput::Click { x, y, count, .. } => Some(DriveInput::Click {
            x,
            y,
            count,
            extend: false,
        }),
        DriveInput::Key { .. } => None,
        input => Some(input),
    }
}

fn chooses_target(input: &DriveInput) -> bool {
    matches!(input, DriveInput::Click { .. })
        || matches!(input, DriveInput::Key { key } if matches!(key.as_str(), "Enter" | "Shift+Enter"))
}

pub(super) fn pick_key(key: &str) -> bool {
    matches!(
        key.strip_prefix("Shift+").unwrap_or(key),
        "ArrowUp" | "ArrowDown" | "ArrowLeft" | "ArrowRight" | "Enter"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_browser_without_pick_extend_gets_plain_clicks_and_no_keys() {
        let click = |extend| DriveInput::Click {
            x: 10.,
            y: 20.,
            count: 1,
            extend,
        };
        assert_eq!(plain(click(true)), Some(click(false)));
        assert_eq!(plain(click(false)), Some(click(false)));
        for key in ["Enter", "Shift+Enter", "ArrowUp"] {
            assert_eq!(plain(DriveInput::Key { key: key.into() }), None);
        }
    }
}
