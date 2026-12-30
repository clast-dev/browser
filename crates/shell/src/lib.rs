//! Browser chrome state and its SDK session.

// Moved to the kit; re-exported so the shell's own paths stay as they were.
#[cfg(any(target_os = "linux", windows))]
use clast_browser_kit::popup_panel;
pub use clast_browser_kit::{
    ActionError, address_prefix, logins, navigation_url, search, search_engines,
};
use clast_browser_kit::{drive, watched_input};

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub mod agents;
pub mod alerts;
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
mod clip;
pub mod history;
#[cfg(target_os = "macos")]
pub mod install;
pub mod instance;
#[cfg(unix)]
pub mod launch;
pub mod login;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
mod recording;
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
mod servers;
pub mod sessions;
pub mod settings;
pub mod settings_search;
#[cfg(target_os = "macos")]
pub use macos::{
    Authenticate, EndpointSource, LoginFillPrompt, LoginStore, Shell, StatusMenu,
    export_site_cookies, host_workspace, open_browser, open_settings, open_shell,
    open_shell_with_idle_timeout, run_app,
};
pub mod status;
pub mod suggest;
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
#[allow(
    dead_code,
    reason = "each window leaves out what only the other one draws, such as its sidebar's layout"
)]
mod ui;
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub use ui::ShellAssets;
pub mod update;
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
mod usage;
#[cfg(any(target_os = "linux", windows))]
pub mod watch_window;
pub mod watched_notes;
#[cfg(any(target_os = "macos", test))]
mod window_frame;

use std::path::Path;

use clast_browser_kit::tabs::{Abilities, TabEvent, TabSession, Tabs};
pub use clast_browser_kit::tabs::{Load, TabCommand, TabRow};
use clast_browser_sdk::{
    Client, DevServerProject, Endpoint, Event, LoadState, Note, Result, Role, Tab, Usage,
};

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
mod cursor_preview;
mod notes;
pub use notes::{NotesAction, NotesFrame, PickerState, Repick};
use tokio::task::JoinSet;

/// A user intent. Tab-specific actions keep the id the user acted on, even
/// if a workspace event changes the selection while the action is queued.
#[derive(Debug)]
pub enum Action {
    Tab(TabCommand),
    Wake(Tab),
    TakeControl(Tab),
    HandBack(Tab),
    Notes(NotesAction),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum DevServers {
    #[default]
    Loading,
    Available(Vec<DevServerProject>),
    Unavailable,
}

/// What the window draws: the tabs with what this app keeps beside them.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Frame {
    tabs: Tabs,
    abilities: Abilities,
    notes: NotesFrame,
    usage: Option<Usage>,
    dev_servers: DevServers,
}

impl Frame {
    /// What the workspace's browser can do with the tabs.
    pub fn abilities(&self) -> Abilities {
        self.abilities
    }

    pub fn notes(&self) -> &NotesFrame {
        &self.notes
    }

    /// The note's tab shows another page than the one the note was pinned
    /// on (#950): the panel offers to go back there instead of reporting
    /// its element missing.
    pub fn note_elsewhere(&self, note: &Note) -> bool {
        self.tabs()
            .iter()
            .find(|tab| tab.tab.0 == note.tab)
            .is_some_and(|tab| !clast_browser_sdk::same_page(&tab.url, &note.url))
    }

    pub fn tabs(&self) -> &[TabRow] {
        self.tabs.tabs()
    }

    /// The workspace's loaded and unloaded tab counts, once the service reported them.
    pub fn usage(&self) -> Option<&Usage> {
        self.usage.as_ref()
    }

    pub fn active(&self) -> Option<&TabRow> {
        self.tabs.active()
    }

    pub fn shows_new_tab(&self) -> bool {
        self.tabs.shows_new_tab()
    }

    pub fn dev_servers(&self) -> &DevServers {
        &self.dev_servers
    }

    pub fn dev_server_action(&self, url: &str) -> Option<Action> {
        let tab = self.active().filter(|_| self.shows_new_tab())?;
        let DevServers::Available(projects) = &self.dev_servers else {
            return None;
        };
        let entry = projects
            .iter()
            .flat_map(|project| &project.servers)
            .find(|entry| entry.url == url)?;
        let load = Load::Address(entry.url.clone());
        Some(Action::Tab(TabCommand::Load(tab.tab.clone(), load)))
    }

    pub fn browser_exit_message(&self) -> Option<&'static str> {
        self.tabs.browser_exit().map(|crashed| {
            if crashed {
                "The browser crashed. Open a new tab to continue."
            } else {
                "The browser stopped. Open a new tab to continue."
            }
        })
    }

    #[cfg(test)]
    fn opened(&mut self, tab: Tab) {
        self.tabs.opened(tab);
    }

    #[cfg(test)]
    fn apply(&mut self, event: &Event) {
        self.tabs.apply(event);
        self.notes.apply_claim_event(event);
    }
}

pub enum SessionEvent {
    Browser(Event),
    NavigationFinished,
    NoteMarkersChanged,
    NoteImagesChanged,
    DevServersChanged,
}

/// The window's tabs with this app's notes, tab counts and dev servers.
/// The GUI renders the frame after dispatching an action or receiving an event.
pub struct Session {
    tabs: TabSession,
    notes: NotesFrame,
    usage: Option<Usage>,
    dev_servers: DevServers,
    markers: notes::MarkerSync,
    captures: notes::CaptureFetch,
    dev_server_scan: JoinSet<Result<Vec<DevServerProject>>>,
}

impl Session {
    /// Connects as the person ([`Endpoint::person_token`]).
    pub async fn connect(endpoint: &Endpoint) -> Result<Self> {
        let (mut tabs, listing) = TabSession::connect(endpoint).await?;
        let usage = tabs.requests().usage().await?;
        let mut notes = NotesFrame::default();
        notes.list_claims(&listing);
        let mut session = Self {
            tabs,
            notes,
            usage: Some(usage),
            dev_servers: DevServers::default(),
            markers: notes::MarkerSync::new(),
            captures: notes::CaptureFetch::new(),
            dev_server_scan: JoinSet::new(),
        };
        if session.tabs().shows_new_tab() {
            session.refresh_dev_servers();
        }
        session.refresh_notes().await;
        Ok(session)
    }

    /// The open tabs, without the copy [`Self::frame`] makes.
    pub fn tabs(&self) -> &Tabs {
        self.tabs.tabs()
    }

    /// Everything the window draws, as it is now.
    pub fn frame(&self) -> Frame {
        Frame {
            tabs: self.tabs().clone(),
            abilities: self.tabs.abilities(),
            notes: self.notes.clone(),
            usage: self.usage.clone(),
            dev_servers: self.dev_servers.clone(),
        }
    }

    pub async fn act(&mut self, action: Action) -> std::result::Result<(), ActionError> {
        let active_may_change = matches!(
            action,
            Action::Tab(TabCommand::Open(_) | TabCommand::Select(_) | TabCommand::Close(_))
        );
        match action {
            Action::Tab(command) => {
                let blank = command == TabCommand::Open(None);
                let selects = matches!(command, TabCommand::Select(_));
                self.tabs.control(command).await?;
                if blank {
                    self.refresh_dev_servers();
                } else if selects {
                    self.discover_dev_servers();
                }
            }
            Action::Wake(tab) => self.tabs.wake(tab).await?,
            Action::TakeControl(tab) => self.tabs.take_control(&tab).await?,
            Action::HandBack(tab) => self.tabs.hand_back(&tab).await?,
            Action::Notes(action) => self.act_on_notes(action).await?,
        }
        if active_may_change {
            self.schedule_markers();
        } else {
            // Stop can end a load that held a sync back.
            self.start_markers();
        }
        Ok(())
    }

    /// Scans for the new-tab page once it shows and no scan has finished.
    fn discover_dev_servers(&mut self) {
        if self.tabs().shows_new_tab() && self.dev_servers == DevServers::Loading {
            self.refresh_dev_servers();
        }
    }

    fn refresh_dev_servers(&mut self) {
        if !matches!(self.tabs.requests().role(), Role::Host { .. })
            || !self.dev_server_scan.is_empty()
        {
            return;
        }
        // Keep usable results on screen while the next scan runs.
        if !matches!(self.dev_servers, DevServers::Available(_)) {
            self.dev_servers = DevServers::Loading;
        }
        let (socket, token) = self.tabs.access();
        self.dev_server_scan.spawn(async move {
            Client::connect(socket, &token)
                .await?
                .browser()
                .list_dev_servers()
                .await
        });
    }

    /// The window released or restored a tab's native view. A sleeping tab
    /// gets no marker sync, since its snapshot would wake it.
    pub fn set_tab_asleep(&mut self, tab: &Tab, asleep: bool) {
        self.markers.set_asleep(tab, asleep);
        self.start_markers();
    }

    /// Re-read the loaded and unloaded tab counts after a tab opens, closes,
    /// sleeps or wakes. The window calls it after publishing the change, so
    /// the extra request never delays the chrome.
    pub async fn refresh_usage(&mut self) -> Result<()> {
        self.usage = Some(self.tabs.requests().usage().await?);
        Ok(())
    }

    /// Wait for a browser event or consume a finished background request.
    /// The waits are cancellation safe when the window receives an action.
    pub async fn recv(&mut self) -> Result<SessionEvent> {
        loop {
            tokio::select! {
                event = self.tabs.recv() => match event? {
                    TabEvent::Browser(event) => return Ok(SessionEvent::Browser(event)),
                    TabEvent::LoadFinished => {
                        self.start_markers();
                        return Ok(SessionEvent::NavigationFinished);
                    }
                },
                () = tokio::time::sleep_until(self.markers.retry_at().unwrap_or_else(tokio::time::Instant::now)),
                    if self.markers.retry_at().is_some() => {
                    self.markers.retry_due();
                    self.start_markers();
                }
                completed = self.markers.jobs.join_next(), if !self.markers.jobs.is_empty() => {
                    let changed = self.finish_markers(completed.and_then(|done| done.ok()));
                    self.start_markers();
                    if changed {
                        return Ok(SessionEvent::NoteMarkersChanged);
                    }
                }
                completed = self.captures.jobs.join_next(), if !self.captures.jobs.is_empty() => {
                    self.finish_captures(completed.and_then(|done| done.ok()));
                    return Ok(SessionEvent::NoteImagesChanged);
                }
                Some(visible) = self.captures.visible.recv() => {
                    self.notes.keep_captures(visible);
                    return Ok(SessionEvent::NoteImagesChanged);
                }
                completed = self.dev_server_scan.join_next(), if !self.dev_server_scan.is_empty() => {
                    self.dev_servers = match completed {
                        Some(Ok(Ok(projects))) => DevServers::Available(projects),
                        _ => DevServers::Unavailable,
                    };
                    return Ok(SessionEvent::DevServersChanged);
                }
            }
        }
    }

    /// Apply a received event.
    pub async fn apply_event(&mut self, event: &Event) -> Result<()> {
        let missed = self.notes.repick_missed(event);
        let cancel = self.notes.apply_picker_event(event);
        self.take_repick(event, missed).await?;
        if let Event::Picked { tab, .. } | Event::PickCancelled { tab } = event {
            self.rearm_annotation(&Tab(tab.clone())).await?;
        }
        self.notes.apply_claim_event(event);
        if let Some(listing) = self.tabs.apply(event).await? {
            self.notes.list_claims(&listing);
        }
        // An agent's open_tab, or a close that leaves a blank tab active,
        // shows the new-tab page without any shell action.
        self.discover_dev_servers();
        for tab in cancel {
            let _ = self.tabs.requests().pick_cancel(&tab).await;
        }
        match event {
            Event::NoteChanged {
                note,
                status: clast_browser_sdk::NoteStatus::Answered,
                ..
            } => {
                self.notes.invalidate_capture(note);
                self.refresh_notes().await;
            }
            Event::Lagged { .. } | Event::BrowserExited { .. } => {
                self.markers.host_changed();
                self.refresh_notes().await;
            }
            // Who has a tab, or its notes, decides which notes nobody has.
            Event::NoteChanged { .. }
            | Event::NoteGroupChanged { .. }
            | Event::NoteLocked { .. }
            | Event::NotesClaimed { .. }
            | Event::SharesChanged => self.refresh_notes().await,
            Event::TabClosed { tab } => {
                self.notes.closed(tab);
                self.markers.set_asleep(&Tab(tab.clone()), false);
                self.schedule_markers();
            }
            Event::TabOpened { .. } => self.schedule_markers(),
            // Markers follow the active page's document, and an element
            // they point at leaving it. A pick outlines its element. Under a
            // dialog a window that leaves takes all of them away.
            Event::NavigationCommitted { tab, .. }
            | Event::UrlChanged { tab, .. }
            | Event::NoteAnchorLost { tab }
            | Event::DialogClosed { tab }
            | Event::Picked { tab, .. }
            | Event::PickCancelled { tab }
            | Event::LoadState {
                tab,
                state: LoadState::Complete,
            } if self
                .tabs()
                .active()
                .is_some_and(|active| active.tab.0 == *tab) =>
            {
                self.schedule_markers();
            }
            // A sync held back by a load resumes however the load ended:
            // a failed or stopped navigation sends no `complete`.
            _ => self.start_markers(),
        }
        Ok(())
    }

    /// Shows a tab the frame knows, with no service round trip, so an
    /// agent's `select_tab` commits right where its deadline was checked.
    /// False when the tab is gone.
    #[cfg(target_os = "macos")]
    pub(crate) fn select_now(&mut self, tab: &Tab) -> bool {
        let selected = self.tabs.select_now(tab);
        if selected {
            self.schedule_markers();
        }
        selected
    }

    /// See [`TabSession::relist`].
    #[cfg(target_os = "macos")]
    pub(crate) async fn relist(&mut self) -> Result<()> {
        let listing = self.tabs.relist().await?;
        self.notes.list_claims(&listing);
        Ok(())
    }
}

/// The sidebar footer's summary of [`Client::usage`].
pub fn usage_label(usage: &Usage) -> String {
    let tabs = usage.loaded_tabs + usage.unloaded_tabs;
    let noun = if tabs == 1 { "tab" } else { "tabs" };
    format!("{tabs} {noun} · {} loaded", usage.loaded_tabs)
}

/// The agent cursor's settings, in the service's state directory
/// (`docs/agent-cursor.md`). The window re-reads it whenever it changes.
pub const AGENT_CURSOR_FILE: &str = "agent-cursor.json";

/// The cursor presets the settings view keeps beside it.
pub const AGENT_CURSOR_PRESETS_FILE: &str = "agent-cursor-presets.json";

/// What Copy for Agent puts on the clipboard (#565): the slash command for
/// agents that have it, and one sentence for those that do not.
/// `notes` asks to read the notes the claim returns, too.
pub fn share_text(code: &str, notes: bool) -> String {
    let ask = if notes {
        "The answer holds my notes on the tab: work on each, then reply to it.\n"
    } else {
        ""
    };
    format!(
        "/clast-browser claim {code}\nUse Clast Browser to claim the tab with this code: {code}\n{ask}"
    )
}

/// Shown the first time someone uses Copy for Agent, and kept short after.
pub const SHARE_WARNING: &str = "Copied for an agent. Paste it into the agent within 10 minutes. \
    The agent can use this tab and the tabs it opens, with your sign-ins: it could open another \
    site there and act as you. Once it has claimed the code, right-click the tab and choose Stop \
    Sharing to end it.";
/// What is left of [`SHARE_WARNING`] once an agent claimed the code.
pub const SHARE_CLAIMED: &str = "An agent has this tab. It can use this tab and the tabs it opens, \
    with your sign-ins: it could open another site there and act as you. Right-click the tab and \
    choose Stop Sharing to end it.";
pub const SHARE_COPIED: &str = "Copied for an agent. Paste it into the agent within 10 minutes.";

/// The same for a personal Chromium tab, where the strip above the page has
/// room for one line. It goes on to say who has the tab.
pub const PERSONAL_COPIED: &str = "Copied for an agent. Paste it into the agent within 10 minutes. \
    It can act here with your sign-ins.";
pub const PERSONAL_SHARED: &str = "An agent has this tab and can act with your sign-ins. \
    Right-click the tab to take control or stop sharing.";
pub const PERSONAL_SHARED_MORE: &str = "Several agents have this tab and can act with your \
    sign-ins. Right-click the tab to take control or stop sharing.";
pub const PERSONAL_CRASHED: &str = "This page crashed. Choose Reload to load it again.";
pub const PERSONAL_ANNOTATED: &str = "The agent waits while you annotate.";
pub const PERSONAL_HELD: &str = "You have control and the agent waits. \
    Right-click the tab to hand it back or stop sharing.";

/// Whether an agent holds a grant to the window's `tab` from Copy for Agent
/// (#565). Grants to project spaces name tabs of other workspaces.
pub fn shares_tab(grants: &[clast_browser_sdk::GrantEntry], tab: &Tab) -> bool {
    grants
        .iter()
        .any(|grant| !grant.own_space && grant.tab.as_deref() == Some(tab.0.as_str()))
}

/// Whether an agent of `grants` would get a note sent on the window's tab
/// `row`: the `holder` of its notes, one connected to the window, or the one
/// that holds the tab, which may connect only for each command.
pub fn reads_notes(
    grants: &[clast_browser_sdk::GrantEntry],
    row: &TabRow,
    holder: Option<&str>,
) -> bool {
    let acts = |grant: &str| row.agent.as_ref().is_some_and(|agent| agent.grant == grant);
    let shared = |grant: &str| row.shared_with.iter().any(|agent| agent.grant == grant);
    holder.is_some()
        || shares_tab(grants, &row.tab)
        || joined(grants)
        // It holds the tab that opened this one. An older service tells only
        // once it acts here.
        || grants.iter().any(|grant| shared(&grant.grant))
        || connected(grants, clast_browser_sdk::JoinRole::Tab).any(|grant| acts(&grant.grant))
}

/// Whether an agent that joined the window is connected: it reads the notes of
/// every tab, also those sent before it came.
pub fn joined(grants: &[clast_browser_sdk::GrantEntry]) -> bool {
    connected(grants, clast_browser_sdk::JoinRole::Agent)
        .next()
        .is_some()
}

fn connected(
    grants: &[clast_browser_sdk::GrantEntry],
    role: clast_browser_sdk::JoinRole,
) -> impl Iterator<Item = &clast_browser_sdk::GrantEntry> {
    let here = move |grant: &&clast_browser_sdk::GrantEntry| {
        !grant.own_space && grant.connected && grant.role == role
    };
    grants.iter().filter(here)
}

/// `copied`, the notice of a copied code, with what becomes of the `notes`
/// drafts that go with it.
pub fn share_notice(copied: &str, notes: u64) -> String {
    match notes {
        0 => copied.to_owned(),
        1 => format!("{copied} Your note stays private until the agent claims the code."),
        n => format!("{copied} Your {n} notes stay private until the agent claims the code."),
    }
}

/// `notice` of a copied code without what [`share_notice`] said of drafts,
/// once the tab has none left.
pub fn share_notice_without_notes(notice: &str) -> Option<&'static str> {
    // The first two start with the last.
    [SHARE_WARNING, PERSONAL_COPIED, SHARE_COPIED]
        .into_iter()
        .find(|copied| notice.starts_with(copied))
}

const SHARE_WARNED_FILE: &str = "shell-share-warned";

/// Whether the person has seen [`SHARE_WARNING`], kept in the service's
/// state directory.
pub fn share_warned(state_dir: &Path) -> bool {
    state_dir.join(SHARE_WARNED_FILE).is_file()
}

pub fn save_share_warned(state_dir: &Path) -> std::io::Result<()> {
    std::fs::write(state_dir.join(SHARE_WARNED_FILE), "yes\n")
}

const SIDEBAR_FILE: &str = "shell-sidebar";

/// Whether the window's tab sidebar was last collapsed. The choice is kept
/// in the service's state directory.
pub fn sidebar_collapsed(state_dir: &Path) -> bool {
    std::fs::read_to_string(state_dir.join(SIDEBAR_FILE))
        .is_ok_and(|value| value.trim() == "collapsed")
}

pub fn save_sidebar_collapsed(state_dir: &Path, collapsed: bool) -> std::io::Result<()> {
    let value = if collapsed {
        "collapsed\n"
    } else {
        "expanded\n"
    };
    std::fs::write(state_dir.join(SIDEBAR_FILE), value)
}

const SIDEBAR_WIDTH_FILE: &str = "shell-sidebar-width";

/// The expanded sidebar's width in points, as the person last dragged it.
/// `None` when it was never resized or the saved value is unreadable.
pub fn sidebar_width(state_dir: &Path) -> Option<f32> {
    std::fs::read_to_string(state_dir.join(SIDEBAR_WIDTH_FILE))
        .ok()?
        .trim()
        .parse::<f32>()
        .ok()
        .filter(|width| width.is_finite() && *width > 0.)
}

pub fn save_sidebar_width(state_dir: &Path, width: f32) -> std::io::Result<()> {
    std::fs::write(
        state_dir.join(SIDEBAR_WIDTH_FILE),
        format!("{}\n", width.round()),
    )
}

const INTERFACE_SIZE_FILE: &str = "shell-interface-size";

/// The sizes the shell's own UI can take, in percent.
pub const INTERFACE_SIZES: [u32; 6] = [80, 90, 100, 110, 125, 150];

/// The size the person chose for the shell's own UI; 100 when there is no
/// choice or the saved one is not in [`INTERFACE_SIZES`].
pub fn interface_size(state_dir: &Path) -> u32 {
    std::fs::read_to_string(state_dir.join(INTERFACE_SIZE_FILE))
        .ok()
        .and_then(|value| value.trim().parse().ok())
        .filter(|percent| INTERFACE_SIZES.contains(percent))
        .unwrap_or(100)
}

pub fn save_interface_size(state_dir: &Path, percent: u32) -> std::io::Result<()> {
    std::fs::write(state_dir.join(INTERFACE_SIZE_FILE), format!("{percent}\n"))
}

#[cfg(test)]
mod tests {
    use super::{
        Event, Frame, INTERFACE_SIZES, PERSONAL_COPIED, SHARE_CLAIMED, SHARE_COPIED, SHARE_WARNING,
        Tab, TabRow, Usage, interface_size, navigation_url, reads_notes, save_interface_size,
        save_share_warned, save_sidebar_collapsed, save_sidebar_width, share_notice,
        share_notice_without_notes, share_text, share_warned, shares_tab, sidebar_collapsed,
        sidebar_width, usage_label,
    };

    #[test]
    fn notes_claims_follow_their_tab() {
        let mut frame = Frame::default();
        for id in ["claimed", "other"] {
            frame.opened(Tab(id.into()));
        }
        let claim = |holder: Option<&str>| Event::NotesClaimed {
            tab: "claimed".into(),
            holder: holder.map(Into::into),
        };
        let holder = |frame: &Frame, tab: usize| {
            let holder = frame.notes().holder(&frame.tabs()[tab].tab);
            holder.map(str::to_owned)
        };
        frame.apply(&claim(Some("Claude Code")));
        assert_eq!(holder(&frame, 0).as_deref(), Some("Claude Code"));
        assert_eq!(holder(&frame, 1), None);
        frame.apply(&claim(None));
        assert_eq!(holder(&frame, 0), None);
        // A claim can arrive before its tab's `tab_opened` (Codex on #839).
        frame.apply(&Event::NotesClaimed {
            tab: "early".into(),
            holder: Some("agent".into()),
        });
        assert_eq!(frame.tabs().len(), 2, "a claim never opens a tab");
        frame.apply(&Event::TabOpened {
            tab: "early".into(),
            identity: None,
        });
        assert_eq!(holder(&frame, 2).as_deref(), Some("agent"));
        // One that ends, or whose tab closes, before the open is dropped.
        for end in [
            Event::NotesClaimed {
                tab: "gone".into(),
                holder: None,
            },
            Event::TabClosed { tab: "gone".into() },
        ] {
            frame.apply(&Event::NotesClaimed {
                tab: "gone".into(),
                holder: Some("agent".into()),
            });
            frame.apply(&end);
            frame.apply(&Event::TabOpened {
                tab: "gone".into(),
                identity: None,
            });
            assert_eq!(holder(&frame, 3), None, "{end:?}");
            frame.apply(&Event::TabClosed { tab: "gone".into() });
        }
    }

    #[test]
    fn browser_exit_explains_the_reason_until_a_new_tab_opens() {
        for (crashed, message) in [
            (false, "The browser stopped. Open a new tab to continue."),
            (true, "The browser crashed. Open a new tab to continue."),
        ] {
            let mut frame = Frame::default();
            frame.opened(Tab("old".into()));
            frame.apply(&Event::BrowserExited { crashed });
            assert!(frame.tabs().is_empty());
            assert!(frame.active().is_none());
            assert_eq!(frame.browser_exit_message(), Some(message));

            let new_tab = Tab("new".into());
            frame.apply(&Event::TabOpened {
                tab: new_tab.0.clone(),
                identity: None,
            });
            assert_eq!(frame.active().unwrap().tab, new_tab);
            assert!(frame.browser_exit_message().is_none());
        }
    }

    #[test]
    fn bare_host_with_url_in_query_gets_https() {
        assert_eq!(
            navigation_url("example.com/login?next=https://example.com/home").unwrap(),
            "https://example.com/login?next=https://example.com/home"
        );
    }

    #[test]
    fn explicit_scheme_is_kept_and_checked() {
        assert_eq!(
            navigation_url(" http://example.com ").unwrap(),
            "http://example.com/"
        );
        assert!(navigation_url("file:///etc/passwd").is_err());
        assert_eq!(navigation_url("about:blank").unwrap(), "about:blank");
    }

    #[test]
    fn usage_label_counts_loaded_and_unloaded_tabs() {
        let usage = |loaded_tabs, unloaded_tabs| Usage {
            loaded_tabs,
            unloaded_tabs,
            max_loaded_tabs: Some(4),
        };
        assert_eq!(usage_label(&usage(1, 0)), "1 tab · 1 loaded");
        assert_eq!(usage_label(&usage(3, 2)), "5 tabs · 3 loaded");
    }

    #[test]
    fn copy_for_agent_text_names_the_command_and_the_code_once_per_line() {
        let text = share_text("c0de", false);
        let lines: Vec<_> = text.lines().collect();
        assert_eq!(lines[0], "/clast-browser claim c0de");
        assert!(lines[1].starts_with("Use Clast Browser to claim the tab"));
        assert!(
            lines[1].ends_with("c0de"),
            "agents without the command get the code too"
        );
        assert_eq!(lines.len(), 2);
        let with_notes = share_text("c0de", true);
        let asks = with_notes.strip_prefix(&text).expect("the same start");
        assert!(asks.contains("my notes on the tab"), "{asks}");
        assert!(asks.contains("reply"), "{asks}");
    }

    #[test]
    fn only_a_grant_to_the_windows_tab_counts_as_shared() {
        let grant = |tab: Option<&str>, own_space: bool| clast_browser_sdk::GrantEntry {
            grant: "g".into(),
            name: "agent".into(),
            project: None,
            scope: None,
            own_space,
            mark: None,
            role: Default::default(),
            tab: tab.map(str::to_owned),
            connected: false,
        };
        let tab = Tab("t1".into());
        assert!(shares_tab(&[grant(Some("t1"), false)], &tab));
        assert!(
            !shares_tab(&[grant(Some("t1"), true)], &tab),
            "a project space's tab"
        );
        assert!(!shares_tab(
            &[grant(Some("t2"), false), grant(None, false)],
            &tab
        ));
    }

    #[test]
    fn only_an_agent_that_gets_a_sent_note_counts() {
        use clast_browser_sdk::{AgentMark, GrantEntry, JoinRole, TabAgent};
        let row = |agent: Option<&str>| {
            let mut row = TabRow::new(Tab("t1".into()));
            row.agent = agent.map(|grant| TabAgent {
                grant: grant.into(),
                name: "agent".into(),
                mark: AgentMark {
                    color: 0,
                    glyph: "Ag".into(),
                },
            });
            row
        };
        let joined = GrantEntry {
            grant: "g1".into(),
            name: "agent".into(),
            project: None,
            scope: None,
            own_space: false,
            mark: None,
            role: JoinRole::Agent,
            tab: None,
            connected: true,
        };
        let tab_grant = |tab: &str, connected| GrantEntry {
            role: JoinRole::Tab,
            tab: Some(tab.into()),
            connected,
            ..joined.clone()
        };
        let plain = row(None);
        assert!(!reads_notes(&[], &plain, None));
        assert!(reads_notes(&[], &plain, Some("agent")));
        assert!(reads_notes(std::slice::from_ref(&joined), &plain, None));
        // The approval outlives the agent, and a space has its own tabs.
        for other in [
            GrantEntry {
                connected: false,
                ..joined.clone()
            },
            GrantEntry {
                own_space: true,
                ..joined.clone()
            },
            GrantEntry {
                role: JoinRole::Feature,
                ..joined.clone()
            },
        ] {
            assert!(!reads_notes(&[other], &plain, None));
        }
        // The CLI holds a shared tab without a connection between commands.
        assert!(reads_notes(&[tab_grant("t1", false)], &plain, None));
        assert!(!reads_notes(&[tab_grant("t2", true)], &plain, None));
        assert!(reads_notes(
            &[tab_grant("t2", true)],
            &row(Some("g1")),
            None
        ));
        // Another agent acted there last.
        let mut opened = row(Some("g2"));
        opened.shared_with = row(Some("g1")).agent.into_iter().collect();
        assert!(reads_notes(&[tab_grant("t2", false)], &opened, None));
    }

    #[test]
    fn a_copied_code_says_what_becomes_of_its_notes() {
        assert_eq!(share_notice(SHARE_COPIED, 0), SHARE_COPIED);
        assert!(share_notice(SHARE_COPIED, 1).contains("Your note stays private until"));
        assert!(share_notice(SHARE_WARNING, 2).contains("Your 2 notes stay private until"));
        for copied in [SHARE_COPIED, SHARE_WARNING, PERSONAL_COPIED] {
            let notice = share_notice(copied, 2);
            assert_eq!(share_notice_without_notes(&notice), Some(copied));
        }
        assert_eq!(share_notice_without_notes(SHARE_CLAIMED), None);
        // The window takes either notice down by its first words.
        assert!(SHARE_WARNING.starts_with(SHARE_COPIED));
        assert!(PERSONAL_COPIED.starts_with(SHARE_COPIED));
    }

    #[test]
    fn the_share_warning_is_shown_once() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!share_warned(dir.path()));
        save_share_warned(dir.path()).unwrap();
        assert!(share_warned(dir.path()));
    }

    #[test]
    fn sidebar_choice_survives_a_relaunch() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!sidebar_collapsed(dir.path()), "expanded by default");
        save_sidebar_collapsed(dir.path(), true).unwrap();
        assert!(sidebar_collapsed(dir.path()));
        save_sidebar_collapsed(dir.path(), false).unwrap();
        assert!(!sidebar_collapsed(dir.path()));
    }

    #[test]
    fn interface_size_survives_a_relaunch() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(interface_size(dir.path()), 100, "never changed");
        for percent in INTERFACE_SIZES {
            save_interface_size(dir.path(), percent).unwrap();
            assert_eq!(interface_size(dir.path()), percent);
        }
        std::fs::write(dir.path().join("shell-interface-size"), "900\n").unwrap();
        assert_eq!(interface_size(dir.path()), 100, "not an offered size");
    }

    #[test]
    fn sidebar_width_survives_a_relaunch() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(sidebar_width(dir.path()), None, "never resized");
        save_sidebar_width(dir.path(), 263.4).unwrap();
        assert_eq!(sidebar_width(dir.path()), Some(263.));
        std::fs::write(dir.path().join("shell-sidebar-width"), "wide\n").unwrap();
        assert_eq!(
            sidebar_width(dir.path()),
            None,
            "unreadable values fall back"
        );
    }
}
