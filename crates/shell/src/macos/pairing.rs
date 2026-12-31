//! Joins, sign-ins and login fills in the Mac window: the shared view, its
//! asks to the service and to the profile host, and the questions the menu
//! bar asks for it.

use clast_browser_sdk::{Client, Endpoint, Error, ErrorCode, Result};
use gpui::{App, Context, Entity, Subscription, Window, prelude::*};

use super::{Command, Shell, menu_bar, page_slot::chrome_view, profile, site_signin};
use crate::alerts::AgentOpen;
use crate::ui::pairing::{PairingAsk, PairingUpdate, PairingView};

#[derive(Clone)]
pub(super) enum PairingCommand {
    Focused,
    Ask(PairingAsk),
}

impl PairingCommand {
    pub(super) async fn run(
        self,
        client: &mut Client,
        endpoint: &Endpoint,
    ) -> Result<Option<PairingUpdate>> {
        let ask = match self {
            Self::Focused => {
                client.browser().focused().await?;
                return Ok(None);
            }
            Self::Ask(ask) => ask,
        };
        match ask {
            PairingAsk::Answer {
                request,
                allow,
                scope,
                own_space,
                role,
            } => {
                let answered = if allow {
                    client
                        .browser()
                        .allow_join_in(request, scope, own_space, role)
                        .await
                } else {
                    client.browser().answer_join(request, false).await
                };
                match answered {
                    Err(error) if error.code() == Some(ErrorCode::UnknownJoin) => {
                        return Ok(Some(PairingUpdate::Ended(request)));
                    }
                    // The prompt stays answerable: the request is still
                    // pending until it ends on its own.
                    Err(Error::Service(error)) => {
                        let message = error.message;
                        return Ok(Some(PairingUpdate::AnswerFailed { request, message }));
                    }
                    result => result?,
                }
                if !allow {
                    return Ok(None);
                }
            }
            PairingAsk::ListGrants => {}
            PairingAsk::Revoke(grant) => client.browser().revoke_grant(None, &grant).await?,
            PairingAsk::AnswerSignin {
                request,
                scope,
                username,
            } => {
                site_signin::answer(request, scope, username);
                return Ok(None);
            }
            PairingAsk::ListSignins => return Ok(Some(site_signins(endpoint, None).await)),
            PairingAsk::RevokeSignin(approval) => {
                return Ok(Some(site_signins(endpoint, Some(&approval)).await));
            }
        }
        Ok(Some(PairingUpdate::Grants(
            client.browser().grants(None).await?,
        )))
    }
}

/// The site sign-in approvals, after revoking `revoke` first. Only the
/// owner reads and ends them, so this connects as the owner.
async fn site_signins(endpoint: &Endpoint, revoke: Option<&str>) -> PairingUpdate {
    let read = async {
        let mut owner = endpoint.journal().await?;
        if let Some(approval) = revoke {
            owner.signin().revoke_site_signin(approval).await?;
        }
        owner.signin().list_site_signins().await
    };
    match read.await {
        Ok(approvals) => PairingUpdate::Signins(approvals),
        Err(error) => PairingUpdate::SigninsFailed(error.to_string()),
    }
}

pub(super) struct PairingUi {
    pub(super) view: Entity<PairingView>,
    _asks: Subscription,
}

impl PairingUi {
    pub(super) fn new(cx: &mut Context<Shell>) -> Self {
        let view = cx.new(|_| PairingView::new(profile::available()));
        let asks = cx.subscribe(&view, |shell, _, ask: &PairingAsk, cx| {
            shell.ask_pairing(Some(ask.clone()), cx);
        });
        Self { view, _asks: asks }
    }
}

impl Shell {
    pub(super) fn pairing<'a>(&self, cx: &'a App) -> &'a PairingView {
        self.pairing.view.read(cx)
    }

    /// Does what the view asks for; false when that is nothing or cannot be
    /// asked now.
    pub(super) fn ask_pairing(&mut self, ask: Option<PairingAsk>, cx: &mut Context<Self>) -> bool {
        let Some(ask) = ask else { return false };
        let answered = match &ask {
            PairingAsk::Answer { request, .. } => Some(*request),
            _ => None,
        };
        let sent = self.send(PairingCommand::Ask(ask), cx);
        if !sent && let Some(request) = answered {
            let view = self.pairing.view.clone();
            view.update(cx, |view, cx| view.unanswered(request, cx));
        }
        sent
    }

    /// Allow (the default scope) or Deny from a notification or the menu,
    /// which may be about a workspace this window no longer has.
    pub(super) fn answer_join_outside(
        &mut self,
        workspace: crate::alerts::Named<'_>,
        join: (u64, bool),
        allow: bool,
        cx: &mut Context<Self>,
    ) {
        if !self.is_own_workspace(workspace) {
            return;
        }
        let view = self.pairing.view.clone();
        let answer = view.update(cx, |view, cx| view.answer_outside(join, allow, cx));
        self.ask_pairing(answer, cx);
    }

    /// Tells the menu bar which join requests it asks about. A new one
    /// (`request`) is asked there when `view.agent_open` shows no window, or
    /// the window is not on screen to show its prompt.
    pub(super) fn sync_joins(
        &mut self,
        request: Option<u64>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(request) = request {
            let seen = chrome_view(window)
                .and_then(|view| view.window())
                .is_some_and(|native| native.isVisible());
            let setting = AgentOpen::read(self.preferences.as_deref());
            if setting != AgentOpen::ShowInactive || !seen {
                self.pairing
                    .view
                    .update(cx, |view, _| view.ask_outside(request));
            }
        }
        self.tell_joins(cx);
    }

    pub(super) fn tell_joins(&self, cx: &App) {
        let workspace = self.workspace.as_deref().unwrap_or_default();
        let asked = self
            .pairing(cx)
            .asked_outside((workspace, self.workspace_made));
        menu_bar::set_joins(cx, asked);
    }

    /// Opens the list of approved agents and sign-ins, empty until fresh
    /// ones arrive.
    pub(super) fn manage_approved_agents(&mut self, cx: &mut Context<Self>) {
        if self.ask_pairing(Some(PairingAsk::ListGrants), cx) {
            self.ask_pairing(Some(PairingAsk::ListSignins), cx);
            let view = self.pairing.view.clone();
            view.update(cx, |view, cx| view.show_grants(cx));
        }
    }
}

impl From<PairingCommand> for Command {
    fn from(command: PairingCommand) -> Self {
        Self::Pairing(command)
    }
}
