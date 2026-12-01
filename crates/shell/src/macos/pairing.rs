use std::collections::VecDeque;

use clast_browser_sdk::{Client, Error, ErrorCode, GrantEntry, JoinScope, Result};
use gpui::{Context, div, prelude::*, px};
use gpui_component::{
    ActiveTheme as _, Disableable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
};

use super::Shell;

pub(super) enum PairingCommand {
    Focused,
    /// `scope` absent with `allow`: the service's default, "this time" in
    /// a profile window.
    Answer {
        request: u64,
        allow: bool,
        scope: Option<JoinScope>,
    },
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
            Self::Answer {
                request,
                allow,
                scope,
            } => {
                let answered = match scope.filter(|_| allow) {
                    Some(scope) => client.allow_join(request, scope).await,
                    None => client.answer_join(request, allow).await,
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
            Self::ListGrants => {}
            Self::Revoke(grant) => client.revoke_grant(&grant).await?,
        }
        Ok(Some(PairingUpdate::Grants(client.list_grants().await?)))
    }
}

pub(super) enum PairingUpdate {
    Requested {
        request: u64,
        name: String,
        project: Option<String>,
    },
    Ended(u64),
    AnswerFailed {
        request: u64,
        message: String,
    },
    ClearRequests,
    Grants(Vec<GrantEntry>),
    /// An agent joined with no prompt: `sessions.auto_allow_join`, or a
    /// project approved "always", named here.
    Joined {
        name: String,
        project: Option<String>,
    },
    /// Whether this window is on the person's profile, where an approval
    /// lasts "this time" unless the person picks the project.
    Profile(bool),
}

/// How long the notice that an agent joined stays.
pub(super) const JOINED_NOTICE_FOR: std::time::Duration = std::time::Duration::from_secs(5);

struct Request {
    id: u64,
    name: String,
    project: Option<String>,
    answering: bool,
}

#[derive(Default)]
pub(super) struct PairingUi {
    pending: VecDeque<Request>,
    managing: bool,
    grants: Option<Vec<GrantEntry>>,
    /// The latest notice that an agent joined, and its number.
    joined: Option<(u64, String)>,
    notices: u64,
    profile: bool,
}

impl PairingUi {
    /// Applies an update; returns an error to show the person, if any.
    pub(super) fn update(&mut self, update: PairingUpdate) -> Option<String> {
        match update {
            PairingUpdate::Requested {
                request,
                name,
                project,
            } => self.pending.push_back(Request {
                id: request,
                name,
                project,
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
            PairingUpdate::Joined { name, project } => {
                self.notices += 1;
                let notice = match project {
                    Some(project) => format!("{name} joined this browser for {project}"),
                    None => format!("{name} joined this browser"),
                };
                self.joined = Some((self.notices, notice));
            }
            PairingUpdate::Profile(profile) => self.profile = profile,
        }
        None
    }

    /// The number of the notice now shown, to clear only that one later.
    pub(super) fn joined_notice(&self) -> Option<u64> {
        self.joined.as_ref().map(|(n, _)| *n)
    }

    /// Clears notice `n` unless a newer one replaced it.
    pub(super) fn clear_joined(&mut self, n: u64) {
        if self.joined_notice() == Some(n) {
            self.joined = None;
        }
    }

    /// The request the prompt shows: its name and reported project.
    pub(super) fn shown_request(&self) -> Option<(String, Option<String>)> {
        let shown = self.pending.front()?;
        Some((shown.name.clone(), shown.project.clone()))
    }

    pub(super) fn is_managing(&self) -> bool {
        self.managing
    }

    /// Opens the approved-agents list, empty until fresh grants arrive.
    pub(super) fn show_grants(&mut self) {
        self.managing = true;
        self.grants = None;
    }
}

impl Shell {
    /// Answers `request` if the prompt still shows it and no answer is in
    /// flight.
    pub(super) fn answer_join_prompt(
        &mut self,
        request: u64,
        allow: bool,
        scope: Option<JoinScope>,
        cx: &mut Context<Self>,
    ) {
        if self
            .pairing
            .pending
            .front()
            .is_some_and(|current| current.id == request && !current.answering)
            && self.send(
                PairingCommand::Answer {
                    request,
                    allow,
                    scope,
                },
                cx,
            )
            && let Some(current) = self.pairing.pending.front_mut()
        {
            current.answering = true;
        }
    }

    /// The id of the request the prompt shows.
    pub(super) fn shown_join_id(&self) -> Option<u64> {
        self.pairing.pending.front().map(|request| request.id)
    }

    pub(super) fn join_prompt(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let joining = self.pairing.pending.front()?;
        let request = joining.id;
        let button = |id, label, allow, scope| {
            Button::new((id, request))
                .small()
                .label(label)
                .disabled(joining.answering)
                .flex_shrink_0()
                .on_click(cx.listener(move |shell, _, _, cx| {
                    shell.answer_join_prompt(request, allow, scope, cx);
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
                        .child(
                            div()
                                .line_clamp(2)
                                .child(format!("{} wants to use this browser", joining.name)),
                        )
                        .when_some(joining.project.clone(), |text, project| {
                            text.child(
                                div()
                                    .text_sm()
                                    .truncate()
                                    .text_color(cx.theme().muted_foreground)
                                    .debug_selector(|| "join-project".to_owned())
                                    .child(format!("Project: {project}")),
                            )
                        }),
                )
                .child(button("deny-join", "Deny", false, None))
                .when(joining.project.is_some(), |prompt| {
                    prompt.child(
                        div()
                            .flex_shrink_0()
                            .debug_selector(|| "allow-join-project".to_owned())
                            .child(button(
                                "allow-join-project",
                                "Always for this project",
                                true,
                                Some(JoinScope::Project),
                            )),
                    )
                })
                .child(
                    div()
                        .flex_shrink_0()
                        .debug_selector(|| "allow-join".to_owned())
                        .child(
                            button("allow-join", allow_label(self.pairing.profile), true, None)
                                .primary(),
                        ),
                ),
        )
    }

    /// A short line naming the agent that joined; it asks nothing.
    pub(super) fn join_notice(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let (_, notice) = self.pairing.joined.as_ref()?;
        Some(
            div()
                .flex_shrink_0()
                .px_4()
                .py_2()
                .text_sm()
                .truncate()
                .border_b_1()
                .border_color(cx.theme().border)
                .bg(cx.theme().muted)
                .text_color(cx.theme().muted_foreground)
                .debug_selector(|| "joined-notice".to_owned())
                .child(notice.clone()),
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
                                        .child(div().truncate().child(entry.name.clone()))
                                        .child(
                                            div()
                                                .text_sm()
                                                .truncate()
                                                .text_color(cx.theme().muted_foreground)
                                                .child(grant_lasts(entry)),
                                        ),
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

/// The allow button's label: in a profile window it lasts this time.
fn allow_label(profile: bool) -> &'static str {
    if profile { "Allow this time" } else { "Allow" }
}

/// How long an approved agent may stay, for the approved-agents list.
fn grant_lasts(entry: &GrantEntry) -> String {
    match (entry.scope, entry.project.as_deref()) {
        (Some(JoinScope::Project), Some(project)) => format!("Always for {project}"),
        (Some(JoinScope::ThisTime), Some(project)) => format!("This time, for {project}"),
        (Some(JoinScope::ThisTime), None) => "This time".into(),
        _ => "Until revoked".into(),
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
            project: None,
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
    fn a_join_notice_clears_only_itself() {
        let mut ui = PairingUi::default();
        let joined = |name: &str, project: Option<&str>| PairingUpdate::Joined {
            name: name.into(),
            project: project.map(str::to_owned),
        };
        ui.update(joined("first", None));
        let first = ui.joined_notice().unwrap();
        ui.update(joined("second", Some("/work/app")));
        ui.clear_joined(first);
        assert_eq!(
            ui.joined.as_ref().map(|(_, n)| n.as_str()),
            Some("second joined this browser for /work/app")
        );
        ui.clear_joined(ui.joined_notice().unwrap());
        assert!(ui.joined.is_none());
    }

    #[test]
    fn the_agent_list_says_how_long_each_grant_lasts() {
        let entry = |scope, project: Option<&str>| GrantEntry {
            grant: "g1".into(),
            name: "agent".into(),
            scope,
            project: project.map(str::to_owned),
        };
        let project = Some(JoinScope::Project);
        let this_time = Some(JoinScope::ThisTime);
        assert_eq!(grant_lasts(&entry(project, Some("/p"))), "Always for /p");
        assert_eq!(grant_lasts(&entry(this_time, None)), "This time");
        assert_eq!(
            grant_lasts(&entry(this_time, Some("/p"))),
            "This time, for /p"
        );
        assert_eq!(grant_lasts(&entry(None, Some("/p"))), "Until revoked");
        assert_eq!(allow_label(true), "Allow this time");
    }

    #[test]
    fn reopening_the_agent_list_waits_for_fresh_grants() {
        let mut ui = PairingUi::default();
        ui.update(PairingUpdate::Grants(vec![GrantEntry {
            grant: "g1".into(),
            name: "old".into(),
            scope: None,
            project: None,
        }]));
        ui.show_grants();
        assert!(ui.grants.is_none());
    }
}
