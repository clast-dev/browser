//! Copy for Agent (#565): the tab menu's share items. Each window
//! connection owns a worker that runs them in order on a host connection of
//! its own, so Stop Sharing never waits behind the window's actions, and
//! tags every reply with that connection so a late one is dropped.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use clast_browser_sdk::{Client, Error, ErrorCode, GrantEntry, Tab};
use gpui::{Context, Pixels, Point, Window};
use objc2_app_kit::NSPasteboard;
use tokio::sync::{mpsc, watch};

use super::{Shell, Update, copy_token};
use crate::{
    SHARE_CLAIMED, SHARE_COPIED, SHARE_WARNING, reads_notes, save_share_warned, share_notice,
    share_notice_without_notes, share_text, share_warned, shares_tab,
};

pub(super) enum ShareCommand {
    /// Read whether `tab` is shared, then show its menu at `at`.
    Menu {
        tab: Tab,
        at: Point<Pixels>,
    },
    /// Copy a code for `tab`; with `notes`, claiming it also sends the
    /// drafts the tab has now.
    Copy {
        tab: Tab,
        notes: bool,
    },
    Stop(Tab),
}

pub(super) enum ShareReply {
    /// Show `tab`'s menu at `at`; `shared` while an agent holds its grant.
    Menu {
        tab: Tab,
        at: Point<Pixels>,
        shared: bool,
    },
    /// A code to put on the clipboard.
    Copied {
        tab: Tab,
        code: String,
        /// The drafts that go with it, when it was copied with the notes.
        notes: Option<u64>,
        /// When it stops working, in Unix milliseconds.
        expires_at: u64,
    },
    Agents(Vec<GrantEntry>),
    Stopped(Tab),
    Failed(String),
}

/// A connection's worker, as the window holds it.
pub(super) struct Sharing {
    pub(super) conn: u64,
    commands: mpsc::Sender<ShareCommand>,
    /// The window's agents, while the worker reads them; `None` until then.
    agents: Option<Vec<GrantEntry>>,
    /// Whether the worker reads the window's agents and reports each change.
    watching: watch::Sender<bool>,
    /// The expiry of the code the notice tells of, until an agent claims it.
    unclaimed: Option<u64>,
}

/// How often the agents are read. No event tells that an agent connected or
/// left.
const AGENTS_EVERY: Duration = Duration::from_secs(2);

/// Ends the worker with its connection.
pub(super) struct Worker(tokio::task::JoinHandle<()>);

impl Drop for Worker {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Starts the worker for the window connection at `socket` with `token`.
pub(super) fn start(
    socket: PathBuf,
    token: String,
    updates: mpsc::Sender<Update>,
) -> (Sharing, Worker) {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let conn = NEXT.fetch_add(1, Ordering::Relaxed);
    let (commands, mut received) = mpsc::channel(8);
    let (watching, mut watched) = watch::channel(false);
    let task = tokio::spawn(async move {
        let mut host: Option<Client> = None;
        let mut reported = None;
        let mut read = tokio::time::interval(AGENTS_EVERY);
        read.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            let reply = tokio::select! {
                command = received.recv() => match command {
                    None => return,
                    Some(command) => {
                        let reply = run(&socket, &token, &mut host, command).await;
                        // The notes already say who lost the tab.
                        read.reset_immediately();
                        reply
                    }
                },
                Ok(()) = watched.changed() => {
                    reported = None;
                    read.reset_immediately();
                    continue;
                }
                _ = read.tick(), if *watched.borrow() => {
                    // Read again at the next tick if the browser did not answer.
                    let Ok(agents) = agents(&socket, &token, &mut host).await else {
                        host = None;
                        continue;
                    };
                    if reported.as_ref() == Some(&agents) {
                        continue;
                    }
                    reported = Some(agents.clone());
                    ShareReply::Agents(agents)
                }
            };
            if updates.send(Update::Share(conn, reply)).await.is_err() {
                return;
            }
        }
    });
    let sharing = Sharing {
        conn,
        commands,
        agents: None,
        watching,
        unclaimed: None,
    };
    (sharing, Worker(task))
}

async fn connected<'a>(
    socket: &PathBuf,
    token: &str,
    host: &'a mut Option<Client>,
) -> Result<&'a mut Client, Error> {
    if host.is_none() {
        *host = Some(Client::connect(socket, token).await?);
    }
    Ok(host.as_mut().expect("connected"))
}

async fn agents(
    socket: &PathBuf,
    token: &str,
    host: &mut Option<Client>,
) -> Result<Vec<GrantEntry>, Error> {
    let host = connected(socket, token, host).await?;
    host.browser().grants(None).await
}

async fn run(
    socket: &PathBuf,
    token: &str,
    host: &mut Option<Client>,
    command: ShareCommand,
) -> ShareReply {
    let reply = async {
        let browser = connected(socket, token, host).await?.browser();
        Ok::<_, Error>(match command {
            ShareCommand::Menu { tab, at } => {
                let shared = shares_tab(&browser.grants(None).await?, &tab);
                ShareReply::Menu { tab, at, shared }
            }
            ShareCommand::Copy { tab, notes } => {
                let share = if notes {
                    browser.share_tab_with_notes(&tab).await?
                } else {
                    browser.share_tab(&tab).await?
                };
                ShareReply::Copied {
                    tab,
                    code: share.code,
                    notes: notes.then_some(share.notes),
                    expires_at: share.expires_at,
                }
            }
            ShareCommand::Stop(tab) => {
                browser.stop_sharing(&tab).await?;
                ShareReply::Stopped(tab)
            }
        })
    };
    match reply.await {
        Ok(reply) => reply,
        Err(Error::Service(error)) if error.code == ErrorCode::Busy => {
            ShareReply::Failed("An agent already has this tab. Choose Stop Sharing first.".into())
        }
        Err(Error::Service(error)) => ShareReply::Failed(error.message),
        // Other errors can quote the reply, which may hold a code.
        Err(_) => {
            *host = None;
            ShareReply::Failed("The browser did not answer. Try again.".into())
        }
    }
}

impl Shell {
    /// The current connection's worker id, if the window can share now.
    pub(super) fn share_conn(&self) -> Option<u64> {
        self.sharing
            .as_ref()
            .filter(|_| self.can_act())
            .map(|sharing| sharing.conn)
    }

    /// Keeps the worker reading the window's agents while the Notes panel or
    /// the notice of an unclaimed code shows, and only then.
    pub(super) fn watch_note_agents(&mut self) {
        let notice = self.shows_share_notice();
        let Some(sharing) = &mut self.sharing else {
            return;
        };
        sharing.unclaimed = sharing.unclaimed.filter(|_| notice);
        let wanted = self.notes_visible || sharing.unclaimed.is_some();
        if *sharing.watching.borrow() != wanted {
            sharing.agents = None;
            sharing.watching.send_replace(wanted);
        }
    }

    fn shows_share_notice(&self) -> bool {
        self.notice
            .as_deref()
            .is_some_and(|notice| notice.starts_with(SHARE_COPIED) || notice == SHARE_CLAIMED)
    }

    /// Whether the paste notice is not for a bar, which would move the
    /// personal page below it.
    pub(super) fn notice_in_strip(&self) -> bool {
        self.personal_tab().is_some() && self.shows_share_notice()
    }

    /// The paste notice of the personal tab on show, for the strip above it.
    pub(super) fn personal_notice(&self) -> Option<&str> {
        let named = self.personal.share_notice.as_ref();
        let own = named.is_some() && named == self.personal_tab();
        self.notice.as_deref().filter(|_| own)
    }

    /// Whether an agent would get a note sent on `tab`. Until the agents are
    /// read, one might.
    pub(super) fn has_note_agent(&self, tab: &Tab) -> bool {
        let agents = self.sharing.as_ref().and_then(|s| s.agents.as_deref());
        let row = self.frame.tabs().iter().find(|row| row.tab == *tab);
        let holder = self.frame.notes().holder(tab);
        agents.is_none_or(|agents| row.is_some_and(|row| reads_notes(agents, row, holder)))
    }

    /// Whether an agent that joined the window would. Until the agents are
    /// read, one might.
    pub(super) fn has_joined_agent(&self) -> bool {
        let agents = self.sharing.as_ref().and_then(|s| s.agents.as_deref());
        agents.is_none_or(crate::joined)
    }

    pub(super) fn send_share(&mut self, command: ShareCommand, cx: &mut Context<Self>) {
        let Some(sharing) = self.sharing.as_ref().filter(|_| self.can_act()) else {
            return;
        };
        if sharing.commands.try_send(command).is_err() {
            self.error = Some("The browser is handling too many actions. Try again.".into());
            cx.notify();
        }
    }

    pub(super) fn share_reply(
        &mut self,
        conn: u64,
        reply: ShareReply,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A reply from an ended or restarting connection names that
        // workspace's tabs, and its codes no longer work.
        // The agents of this connection stay true through a restart that is
        // refused, and the worker reports them once.
        let agents = matches!(reply, ShareReply::Agents(_));
        let current = self.sharing.as_ref().map(|sharing| sharing.conn);
        if (if agents { current } else { self.share_conn() }) != Some(conn) {
            return;
        }
        match reply {
            ShareReply::Menu { tab, at, shared } => {
                return self.show_tab_menu(tab, at, shared, window, cx);
            }
            // A tab that closed meanwhile took its code along.
            ShareReply::Copied { tab, .. } if !self.frame.tabs().iter().any(|r| r.tab == tab) => {
                return;
            }
            ShareReply::Copied {
                tab,
                code,
                notes,
                expires_at,
            } => {
                self.copy_share(&code, notes);
                self.share_notice_tab = Some(tab);
                // The notes can be sent before the code is here.
                self.sync_share_notice();
                if let Some(sharing) = &mut self.sharing {
                    sharing.unclaimed = Some(expires_at);
                }
                self.watch_note_agents();
                let left = (UNIX_EPOCH + Duration::from_millis(expires_at))
                    .duration_since(SystemTime::now())
                    .unwrap_or_default();
                cx.spawn(async move |shell, cx| {
                    cx.background_executor().timer(left).await;
                    let _ = shell.update(cx, |shell, cx| shell.code_expired(expires_at, cx));
                })
                .detach();
            }
            ShareReply::Agents(agents) => {
                let claimed = self
                    .share_notice_tab
                    .as_ref()
                    .is_some_and(|tab| shares_tab(&agents, tab));
                if let Some(sharing) = self.sharing.as_mut().filter(|s| *s.watching.borrow()) {
                    sharing.agents = Some(agents);
                }
                if claimed {
                    self.code_claimed();
                } else {
                    self.share_ended();
                }
            }
            ShareReply::Stopped(tab) => self.drop_share_notice(Some(&tab)),
            ShareReply::Failed(message) => self.error = Some(message),
        }
        cx.notify();
    }

    /// Copies a tab's code for an agent and says so, in place of the notice
    /// of an earlier one. `notes` counts the drafts that go with it.
    pub(super) fn copy_share(&mut self, code: &str, notes: Option<u64>) {
        let notice = share_notice(self.share_notice(), notes.unwrap_or(0));
        self.copy_code(&share_text(code, notes.is_some()), notice);
    }

    pub(super) fn copy_code(&mut self, text: &str, notice: String) {
        copy_token(&NSPasteboard::generalPasteboard(), text);
        self.notice = Some(notice);
        self.share_notice_tab = None;
        self.personal.share_notice = None;
        if let Some(sharing) = &mut self.sharing {
            sharing.unclaimed = None;
        }
    }

    /// Takes the paste notice down if it names `tab`'s code, or any code
    /// when `tab` is `None`.
    pub(super) fn drop_share_notice(&mut self, tab: Option<&Tab>) {
        let named = tab.is_none_or(|tab| self.share_notice_tab.as_ref() == Some(tab));
        if named && self.shows_share_notice() {
            self.notice = None;
        }
        if named {
            self.share_notice_tab = None;
            self.personal.share_notice = None;
        }
    }

    /// Once the copied code's tab has no draft left, as after Send, the
    /// notice no longer says that its notes are private. The code still works.
    pub(super) fn sync_share_notice(&mut self) {
        let shown = self.personal.share_notice.as_ref() == self.personal_tab();
        let sent = if let Some(tab) = &self.share_notice_tab {
            self.frame.notes().no_drafts_on(tab)
        } else {
            // Without a tab yet, the watch has not read its notes.
            let notes = self.watched_notes().filter(|_| shown);
            notes.is_some_and(|notes| {
                let open = notes.frame.active();
                open.is_some_and(|open| notes.frame.notes().no_drafts_on(&open.tab))
            })
        };
        if sent && let Some(copied) = self.notice.as_deref().and_then(share_notice_without_notes) {
            self.notice = Some(copied.into());
        }
    }

    /// The copied code is spent: only what its agent can do still needs
    /// saying, the first time.
    fn code_claimed(&mut self) {
        match self.notice.as_deref() {
            Some(notice) if notice.starts_with(SHARE_WARNING) => {
                self.notice = Some(SHARE_CLAIMED.into());
            }
            Some(SHARE_CLAIMED) => {}
            _ => self.drop_share_notice(None),
        }
        if let Some(sharing) = &mut self.sharing {
            sharing.unclaimed = None;
        }
        self.watch_note_agents();
    }

    /// Takes down the notice of the code that worked until `expires_at`, if
    /// nobody claimed it.
    fn code_expired(&mut self, expires_at: u64, cx: &mut Context<Self>) {
        let unclaimed = self.sharing.as_ref().and_then(|s| s.unclaimed);
        if unclaimed == Some(expires_at) {
            self.drop_share_notice(None);
            self.watch_note_agents();
            cx.notify();
        }
    }

    /// Takes down what the tab's agent can do once its grant ended.
    pub(super) fn share_ended(&mut self) {
        if self.notice.as_deref() == Some(SHARE_CLAIMED) {
            self.drop_share_notice(None);
        }
    }

    /// The warning the first Copy for Agent shows, and a short note after.
    fn share_notice(&self) -> &'static str {
        let Some(dir) = self.preferences.as_deref() else {
            return SHARE_WARNING;
        };
        if share_warned(dir) {
            return SHARE_COPIED;
        }
        if let Err(error) = save_share_warned(dir) {
            eprintln!("clast-browser-shell: cannot record the share warning: {error}");
        }
        SHARE_WARNING
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use clast_browser_engine_fake::FakeEngine;
    use clast_browser_sdk::JoinRole;
    use clast_browser_service::Service;

    use super::*;

    /// Else the panel offers to send a note to an agent that is gone.
    #[tokio::test]
    async fn stop_sharing_reads_the_agents_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("browser.sock");
        let (service, owner) = Service::new(FakeEngine, dir.path().join("files"));
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        tokio::spawn(service.serve(listener));
        let mut owner = Client::connect(&socket, &owner).await.unwrap();
        let grant = owner.create_workspace().await.unwrap();
        let id = grant.workspace;
        let browser = owner.browser();
        let issued = browser.issue_grant(&id, "agent", JoinRole::Feature);
        let agent = issued.await.unwrap();

        let (updates, mut received) = mpsc::channel(8);
        let (sharing, _worker) = start(socket, grant.host_token, updates);
        let mut agents = async || loop {
            if let Some(Update::Share(_, ShareReply::Agents(agents))) = received.recv().await {
                return agents.len();
            }
        };
        sharing.watching.send_replace(true);
        assert_eq!(agents().await, 1);
        let read = Instant::now();
        let browser = owner.browser();
        browser.revoke_grant(Some(&id), &agent.grant).await.unwrap();
        // Refused, as this workspace has no app: only the read counts.
        let stop = ShareCommand::Stop(Tab("t1".into()));
        sharing.commands.send(stop).await.unwrap();
        assert_eq!(agents().await, 0);
        assert!(read.elapsed() < AGENTS_EVERY / 2);
    }
}
