//! Copy for Agent (#565): the tab menu's share items. Each window
//! connection owns a worker that runs them in order on a host connection of
//! its own, so Stop Sharing never waits behind the window's actions, and
//! tags every reply with that connection so a late one is dropped.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use clast_browser_sdk::{Client, Error, ErrorCode, Tab};
use gpui::{Context, Pixels, Point, Window};
use objc2_app_kit::NSPasteboard;
use tokio::sync::mpsc;

use super::{Shell, Update, copy_token};
use crate::{SHARE_COPIED, SHARE_WARNING, save_share_warned, share_text, share_warned, shares_tab};

pub(super) enum ShareCommand {
    /// Read whether `tab` is shared, then show its menu at `at`.
    Menu {
        tab: Tab,
        at: Point<Pixels>,
    },
    Copy(Tab),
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
    },
    Stopped(Tab),
    Failed(String),
}

/// A connection's worker, as the window holds it.
pub(super) struct Sharing {
    pub(super) conn: u64,
    commands: mpsc::Sender<ShareCommand>,
}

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
    let task = tokio::spawn(async move {
        let mut host: Option<Client> = None;
        while let Some(command) = received.recv().await {
            let reply = run(&socket, &token, &mut host, command).await;
            if updates.send(Update::Share(conn, reply)).await.is_err() {
                return;
            }
        }
    });
    (Sharing { conn, commands }, Worker(task))
}

async fn run(
    socket: &PathBuf,
    token: &str,
    host: &mut Option<Client>,
    command: ShareCommand,
) -> ShareReply {
    let reply = async {
        if host.is_none() {
            *host = Some(Client::connect(socket, token).await?);
        }
        let browser = host.as_mut().expect("connected").browser();
        Ok::<_, Error>(match command {
            ShareCommand::Menu { tab, at } => {
                let shared = shares_tab(&browser.grants(None).await?, &tab);
                ShareReply::Menu { tab, at, shared }
            }
            ShareCommand::Copy(tab) => {
                let code = browser.share_tab(&tab).await?.code;
                ShareReply::Copied { tab, code }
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
        if self.share_conn() != Some(conn) {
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
            ShareReply::Copied { tab, code } => {
                copy_token(&NSPasteboard::generalPasteboard(), &share_text(&code));
                self.notice = Some(self.share_notice().into());
                self.share_notice_tab = Some(tab);
            }
            ShareReply::Stopped(tab) => self.drop_share_notice(Some(&tab)),
            ShareReply::Failed(message) => self.error = Some(message),
        }
        cx.notify();
    }

    /// Takes the paste notice down if it names `tab`'s code, or any code
    /// when `tab` is `None`.
    pub(super) fn drop_share_notice(&mut self, tab: Option<&Tab>) {
        let named = tab.is_none_or(|tab| self.share_notice_tab.as_ref() == Some(tab));
        let showing = self
            .notice
            .as_deref()
            .is_some_and(|notice| [SHARE_WARNING, SHARE_COPIED].contains(&notice));
        if named && showing {
            self.notice = None;
        }
        if named {
            self.share_notice_tab = None;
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
