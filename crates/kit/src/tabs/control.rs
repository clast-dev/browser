//! One way to control a visible tab, whatever opened or draws it (#536).
//!
//! A window sends [`TabCommand`]s to a [`TabControl`] and follows the
//! [`TabChange`]s that come back. [`SessionTabs`] is the one for the tabs of
//! a service workspace. An app that keeps other tabs too, such as a personal
//! browser of its own, implements the trait for them, and its buttons work
//! on every kind.
//!
//! Showing a tab is not part of it, because it differs: see [`Surface`].

use std::fmt;

use clast_browser_sdk::{Capability, Error, Tab, WorkspaceCapabilities};
use tokio::sync::mpsc;

use super::{Load, TabEvent, TabRow, TabSession, Tabs};
use crate::ActionError;

/// What a person does with the tabs of a window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TabCommand {
    /// Opens a tab and shows it, on this address if there is one.
    Open(Option<String>),
    Select(Tab),
    Close(Tab),
    Load(Tab, Load),
    /// Ends the tab's load.
    Stop(Tab),
}

impl TabCommand {
    /// The tab it is for; none for a tab yet to open.
    pub fn tab(&self) -> Option<&Tab> {
        match self {
            Self::Open(_) => None,
            Self::Select(tab) | Self::Close(tab) | Self::Load(tab, _) | Self::Stop(tab) => {
                Some(tab)
            }
        }
    }

    /// What a tab must be able to do for it.
    pub fn needs(&self) -> &'static [Ability] {
        match self {
            Self::Open(None) => &[Ability::Open],
            Self::Open(Some(_)) => &[Ability::Open, Ability::Go],
            Self::Select(_) => &[Ability::Select],
            Self::Close(_) => &[Ability::Close],
            Self::Load(_, Load::Address(_)) => &[Ability::Go],
            Self::Load(_, Load::Back) => &[Ability::Back],
            Self::Load(_, Load::Forward) => &[Ability::Forward],
            Self::Load(_, Load::Reload) => &[Ability::Reload],
            Self::Stop(_) => &[Ability::Stop],
        }
    }

    /// The first thing it needs that is not supported.
    pub fn missing(&self, supports: impl Fn(Ability) -> bool) -> Option<Ability> {
        self.needs().iter().copied().find(|need| !supports(*need))
    }
}

/// One thing a tab may be able to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ability {
    Open,
    Select,
    Close,
    /// Load an address.
    Go,
    Back,
    Forward,
    Reload,
    Stop,
}

impl fmt::Display for Ability {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Open => "open a tab",
            Self::Select => "be selected",
            Self::Close => "be closed",
            Self::Go => "go to an address",
            Self::Back => "go back",
            Self::Forward => "go forward",
            Self::Reload => "reload",
            Self::Stop => "stop loading",
        })
    }
}

/// What the browser of a service workspace can do with its tabs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Abilities {
    open: bool,
    go: bool,
    history: bool,
}

impl Abilities {
    pub const ALL: Self = Self {
        open: true,
        go: true,
        history: true,
    };

    pub fn supports(self, ability: Ability) -> bool {
        match ability {
            Ability::Open => self.open,
            Ability::Go => self.go,
            Ability::Back | Ability::Forward | Ability::Reload | Ability::Stop => self.history,
            Ability::Select | Ability::Close => true,
        }
    }
}

impl Default for Abilities {
    fn default() -> Self {
        Self::ALL
    }
}

impl From<&WorkspaceCapabilities> for Abilities {
    fn from(workspace: &WorkspaceCapabilities) -> Self {
        let has = |capability| workspace.capabilities.contains(&capability);
        Self {
            open: has(Capability::Open),
            go: has(Capability::Navigate),
            history: has(Capability::History),
        }
    }
}

/// How a window shows a tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Surface {
    /// The app mounts the page's native view, and the system gives it the
    /// person's input.
    Native,
    /// The app draws the page's frames and sends it the person's input, as
    /// [`crate::tab_control`] does.
    Streamed,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ControlError {
    #[error("This tab cannot {0}.")]
    Unsupported(Ability),
    /// The command did not get through, with what to tell the person.
    #[error("{0}")]
    NotSent(String),
}

/// Tabs of one kind, as a window controls them. A call returns at once. What
/// comes of it arrives where the implementation reports it: [`SessionTabs`]
/// hands out [`TabChange`]s, and a window that runs its own [`TabSession`]
/// draws from that session's [`Tabs`].
pub trait TabControl {
    fn surface(&self) -> Surface;

    /// Whether the tabs can do this at all. Leave out the button for one that
    /// cannot. What only does not work now, like going back on the first
    /// page, is the [`TabRow`]'s to say.
    fn supports(&self, ability: Ability) -> bool;

    /// Passes a supported command on. Windows call [`Self::control`].
    fn send(&mut self, command: TabCommand) -> Result<(), String>;

    fn control(&mut self, command: TabCommand) -> Result<(), ControlError> {
        if let Some(missing) = command.missing(|need| self.supports(need)) {
            return Err(ControlError::Unsupported(missing));
        }
        self.send(command).map_err(ControlError::NotSent)
    }
}

/// What became of the tabs, whoever changed them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TabChange {
    /// A tab opened. What it shows follows.
    Opened(Tab),
    /// The tab's address, title, history or load state.
    Changed(TabRow),
    /// The window shows this tab now, or none.
    Shown(Option<Tab>),
    Closed(Tab),
    /// What to tell the person, about a tab or about all of them.
    Failed(Option<Tab>, String),
}

/// Controls the tabs of a service workspace. Dropping it ends the session.
pub struct SessionTabs {
    commands: mpsc::UnboundedSender<TabCommand>,
    abilities: Abilities,
    surface: Surface,
}

impl SessionTabs {
    /// Runs `session` on this Tokio runtime. The changes begin with the tabs
    /// already open and end when the connection is lost.
    pub fn start(session: TabSession) -> (Self, mpsc::UnboundedReceiver<TabChange>) {
        let (commands, received) = mpsc::unbounded_channel();
        let (changes, reported) = mpsc::unbounded_channel();
        let tabs = Self {
            commands,
            abilities: session.abilities(),
            surface: session.surface(),
        };
        tokio::spawn(run(session, received, changes));
        (tabs, reported)
    }
}

impl TabControl for SessionTabs {
    fn surface(&self) -> Surface {
        self.surface
    }

    fn supports(&self, ability: Ability) -> bool {
        self.abilities.supports(ability)
    }

    fn send(&mut self, command: TabCommand) -> Result<(), String> {
        let sent = self.commands.send(command);
        sent.map_err(|_| "The browser connection closed.".into())
    }
}

async fn run(
    mut session: TabSession,
    mut commands: mpsc::UnboundedReceiver<TabCommand>,
    changes: mpsc::UnboundedSender<TabChange>,
) {
    let mut reported = Tabs::default();
    loop {
        for change in session.tabs().changes_since(&reported) {
            if changes.send(change).is_err() {
                return;
            }
        }
        reported.clone_from(session.tabs());
        let (tab, goes_on, error) = tokio::select! {
            command = commands.recv() => {
                let Some(command) = command else { return };
                let tab = command.tab().cloned();
                let Err(error) = session.control(command).await else { continue };
                // Only this one request was refused. Anything else is the
                // end of the connection.
                let refused = matches!(
                    error,
                    ActionError::InvalidAddress
                        | ActionError::Unsupported(_)
                        | ActionError::Sdk(Error::Service(_))
                );
                (tab, refused, error)
            }
            event = session.recv() => {
                let applied = match event {
                    Ok(TabEvent::Browser(event)) => session.apply(&event).await.map(drop),
                    Ok(TabEvent::LoadFinished) => Ok(()),
                    Err(error) => Err(error),
                };
                // Without what the event brought, the tabs would be wrong
                // from here on.
                let Err(error) = applied else { continue };
                (None, false, error.into())
            }
        };
        let _ = changes.send(TabChange::Failed(tab, error.to_string()));
        if !goes_on {
            return;
        }
    }
}

impl Tabs {
    /// What a window that last saw `earlier` has to hear.
    fn changes_since(&self, earlier: &Self) -> Vec<TabChange> {
        let mut changes = Vec::new();
        for old in &earlier.tabs {
            if self.get(&old.tab).is_none() {
                changes.push(TabChange::Closed(old.tab.clone()));
            }
        }
        for row in &self.tabs {
            let old = earlier.get(&row.tab);
            if old.is_none() {
                changes.push(TabChange::Opened(row.tab.clone()));
            }
            if old != Some(row) {
                changes.push(TabChange::Changed(row.clone()));
            }
        }
        if self.active != earlier.active {
            changes.push(TabChange::Shown(self.active.clone()));
        }
        if self.browser_exit.is_some() && earlier.browser_exit.is_none() {
            changes.push(TabChange::Failed(None, "The browser stopped.".into()));
        }
        changes
    }
}
