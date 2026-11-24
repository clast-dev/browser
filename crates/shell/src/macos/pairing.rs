use std::collections::VecDeque;

use clast_browser_sdk::{Client, Error, ErrorCode, GrantEntry, Result};
use gpui::{Context, div, prelude::*, px};
use gpui_component::{
    ActiveTheme as _, Disableable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
};

use super::Shell;

pub(super) enum PairingCommand {
    Focused,
    Answer { request: u64, allow: bool },
    ListGrants,
    Revoke(String),
}

impl PairingCommand {
    pub(super) async fn run(self, client: &mut Client) -> Result<Option<PairingUpdate>> {
        match self {
            Self::Focused => {
                client.focused().await?;
                return Ok(None);
            }
            Self::Answer { request, allow } => {
                match client.answer_join(request, allow).await {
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
            Self::ListGrants => {}
            Self::Revoke(grant) => client.revoke_grant(&grant).await?,
        }
        Ok(Some(PairingUpdate::Grants(client.list_grants().await?)))
    }
}

pub(super) enum PairingUpdate {
    Requested { request: u64, name: String },
    Ended(u64),
    AnswerFailed { request: u64, message: String },
    ClearRequests,
    Grants(Vec<GrantEntry>),
}

struct Request {
    id: u64,
    name: String,
    answering: bool,
}

#[derive(Default)]
pub(super) struct PairingUi {
    pending: VecDeque<Request>,
    managing: bool,
    grants: Option<Vec<GrantEntry>>,
}

impl PairingUi {
    /// Applies an update; returns an error to show the person, if any.
    pub(super) fn update(&mut self, update: PairingUpdate) -> Option<String> {
        match update {
            PairingUpdate::Requested { request, name } => self.pending.push_back(Request {
                id: request,
                name,
                answering: false,
            }),
            PairingUpdate::Ended(request) => self.pending.retain(|entry| entry.id != request),
            PairingUpdate::AnswerFailed { request, message } => {
                if let Some(entry) = self.pending.iter_mut().find(|entry| entry.id == request) {
                    entry.answering = false;
                }
                return Some(message);
            }
            PairingUpdate::ClearRequests => self.pending.clear(),
            PairingUpdate::Grants(grants) => self.grants = Some(grants),
        }
        None
    }

    /// Opens the approved-agents list, empty until fresh grants arrive.
    pub(super) fn show_grants(&mut self) {
        self.managing = true;
        self.grants = None;
    }
}

impl Shell {
    pub(super) fn join_prompt(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let joining = self.pairing.pending.front()?;
        let request = joining.id;
        let button = |id, label, allow| {
            Button::new((id, request))
                .small()
                .label(label)
                .disabled(joining.answering)
                .flex_shrink_0()
                .on_click(cx.listener(move |shell, _, _, cx| {
                    if shell
                        .pairing
                        .pending
                        .front()
                        .is_some_and(|current| current.id == request && !current.answering)
                        && shell.send(PairingCommand::Answer { request, allow }, cx)
                        && let Some(current) = shell.pairing.pending.front_mut()
                    {
                        current.answering = true;
                    }
                }))
        };
        Some(
            div()
                .flex()
                .flex_shrink_0()
                .items_center()
                .gap_2()
                .px_4()
                .py_2()
                .border_b_1()
                .border_color(cx.theme().border)
                .bg(cx.theme().muted)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .line_clamp(2)
                        .child(format!("{} wants to use this browser", joining.name)),
                )
                .child(button("deny-join", "Deny", false))
                .child(
                    div()
                        .flex_shrink_0()
                        .debug_selector(|| "allow-join".to_owned())
                        .child(button("allow-join", "Allow", true).primary()),
                ),
        )
    }

    pub(super) fn approved_agents(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        if !self.pairing.managing {
            return None;
        }
        let (empty, grants) = match self.pairing.grants.as_deref() {
            None => (Some("Loading approved agents…"), &[][..]),
            Some([]) => (Some("No agents have been approved."), &[][..]),
            Some(grants) => (None, grants),
        };
        Some(
            div()
                .flex_shrink_0()
                .px_4()
                .py_2()
                .border_b_1()
                .border_color(cx.theme().border)
                .bg(cx.theme().muted)
                .child(
                    div()
                        .flex()
                        .justify_between()
                        .items_center()
                        .child("Approved agents")
                        .child(
                            Button::new("close-approved-agents")
                                .ghost()
                                .small()
                                .label("Close")
                                .on_click(cx.listener(|shell, _, _, cx| {
                                    shell.pairing.managing = false;
                                    cx.notify();
                                })),
                        ),
                )
                .when_some(empty, |panel, message| panel.child(message))
                .child(
                    div()
                        .id("approved-agent-list")
                        .max_h(px(144.))
                        .overflow_y_scroll()
                        .children(grants.iter().map(|entry| {
                            let grant = entry.grant.clone();
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .py_1()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .child(entry.name.clone()),
                                )
                                .child(
                                    Button::new(format!("revoke-{grant}"))
                                        .small()
                                        .label("Revoke")
                                        .on_click(cx.listener(move |shell, _, _, cx| {
                                            shell.send(PairingCommand::Revoke(grant.clone()), cx);
                                        })),
                                )
                        })),
                ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_answer_leaves_the_prompt_answerable() {
        let mut ui = PairingUi::default();
        ui.update(PairingUpdate::Requested {
            request: 3,
            name: "agent".into(),
        });
        ui.pending[0].answering = true;
        let shown = ui.update(PairingUpdate::AnswerFailed {
            request: 3,
            message: "busy".into(),
        });
        assert_eq!(shown.as_deref(), Some("busy"));
        assert!(!ui.pending[0].answering);
    }

    #[test]
    fn reopening_the_agent_list_waits_for_fresh_grants() {
        let mut ui = PairingUi::default();
        ui.update(PairingUpdate::Grants(vec![GrantEntry {
            grant: "g1".into(),
            name: "old".into(),
        }]));
        ui.show_grants();
        assert!(ui.grants.is_none());
    }
}
