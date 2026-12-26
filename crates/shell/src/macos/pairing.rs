use std::collections::VecDeque;

use clast_browser_sdk::{
    Client, Endpoint, Error, ErrorCode, GrantEntry, JoinRole, JoinScope, LoginField, Result,
    SigninEntry, SigninKind, SigninScope,
};
use gpui::{AnyElement, App, Context, Div, SharedString, Window, div, prelude::*};
use gpui_component::{
    ActiveTheme as _, Disableable as _, IconName, Selectable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
};

use super::theme;
use super::{
    Shell, menu_bar,
    page_slot::chrome_view,
    site_signin::{self, LoginFillAsk, SigninRequest},
};
use crate::alerts::{AgentOpen, Alert};
use crate::ui::sessions::{AGENT_CHIP, agent_chip};

#[derive(Clone)]
pub(super) enum PairingCommand {
    Focused,
    /// `scope` absent with `allow`: the service's default, "this time" in
    /// a profile window.
    Answer {
        request: u64,
        allow: bool,
        scope: Option<JoinScope>,
        /// The project's own space, not this window.
        own_space: bool,
        /// The role the prompt showed: a feature's approval names it.
        role: JoinRole,
    },
    ListGrants,
    Revoke(String),
    /// Answers a site sign-in or login fill request, or denies it with no
    /// `scope`. A fill names the saved login the person picked.
    AnswerSignin {
        request: u64,
        scope: Option<SigninScope>,
        username: Option<String>,
    },
    ListSignins,
    RevokeSignin(String),
}

impl PairingCommand {
    pub(super) async fn run(
        self,
        client: &mut Client,
        endpoint: &Endpoint,
    ) -> Result<Option<PairingUpdate>> {
        match self {
            Self::Focused => {
                client.browser().focused().await?;
                return Ok(None);
            }
            Self::Answer {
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
            Self::ListGrants => {}
            Self::Revoke(grant) => client.browser().revoke_grant(None, &grant).await?,
            Self::AnswerSignin {
                request,
                scope,
                username,
            } => {
                site_signin::answer(request, scope, username);
                return Ok(None);
            }
            Self::ListSignins => return Ok(Some(site_signins(endpoint, None).await)),
            Self::RevokeSignin(approval) => {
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

pub(super) enum PairingUpdate {
    Requested {
        request: u64,
        name: String,
        project: Option<String>,
        own_space: bool,
        role: JoinRole,
    },
    Ended(u64),
    AnswerFailed {
        request: u64,
        message: String,
    },
    ClearRequests,
    Grants(Vec<GrantEntry>),
    /// The site sign-ins waiting for the person.
    SigninRequests(Vec<SigninRequest>),
    Signins(Vec<SigninEntry>),
    SigninsFailed(String),
    /// An agent joined with no prompt: `sessions.auto_allow_join`, or a
    /// project approved "always", named here.
    Joined {
        name: String,
        project: Option<String>,
        own_space: bool,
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
    /// Where an approval puts the agent: its project's own space, or this
    /// window. What it asked for until the person picks.
    own_space: bool,
    role: JoinRole,
    answering: bool,
    /// The question asked outside the window too, where the person does not
    /// see its prompt: for the place the agent asked for.
    outside: Option<bool>,
}

impl Request {
    /// Who asks, as the person reads it: a feature says it is one.
    fn asker(&self) -> String {
        match self.role {
            JoinRole::Feature => format!("The feature {}", self.name),
            _ => self.name.clone(),
        }
    }

    /// An agent's request may be approved "always" or for its own space; a
    /// feature's never is.
    fn offers_project(&self) -> bool {
        self.project.is_some() && self.role.is_agent()
    }
}

#[derive(Default)]
pub(super) struct PairingUi {
    pending: VecDeque<Request>,
    managing: bool,
    grants: Option<Vec<GrantEntry>>,
    signin_requests: Vec<SigninRequest>,
    /// The login the person picked for the login fill the prompt shows,
    /// with that request's id; the first one until they pick.
    fill_pick: Option<(u64, String)>,
    signins: Option<Vec<SigninEntry>>,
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
                own_space,
                role,
            } => self.pending.push_back(Request {
                id: request,
                name,
                project,
                own_space,
                role,
                answering: false,
                outside: None,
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
            PairingUpdate::SigninRequests(requests) => self.signin_requests = requests,
            PairingUpdate::Signins(approvals) => self.signins = Some(approvals),
            PairingUpdate::SigninsFailed(message) => {
                self.signins = Some(Vec::new());
                return Some(message);
            }
            PairingUpdate::Joined {
                name,
                project,
                own_space,
            } => {
                self.notices += 1;
                let notice = match project {
                    Some(project) if own_space => {
                        format!("{name} works in its own space for {project}")
                    }
                    Some(project) => format!("{name} joined this browser for {project}"),
                    None => format!("{name} joined this browser"),
                };
                self.joined = Some((self.notices, notice));
            }
            PairingUpdate::Profile(profile) => self.profile = profile,
        }
        None
    }

    /// Asks request `id` outside the window too.
    pub(super) fn ask_outside(&mut self, id: u64) {
        if let Some(request) = self.pending.iter_mut().find(|request| request.id == id) {
            request.outside = Some(request.own_space);
        }
    }

    /// The requests asked outside the window of `workspace`.
    pub(super) fn asked_outside(&self, workspace: &str) -> Vec<Alert> {
        self.pending
            .iter()
            .filter_map(|request| {
                let (own_space, project) = (request.outside?, request.project.clone());
                let join = (request.id, own_space);
                Some(Alert::join(
                    workspace.to_owned(),
                    join,
                    &request.asker(),
                    project,
                ))
            })
            .collect()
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
        self.signins = None;
    }

    /// The site sign-in the prompt shows: the agent's workspace, the site
    /// and the project it reported.
    pub(super) fn shown_signin(&self) -> Option<(String, String, Option<String>)> {
        let shown = self.signin_requests.first()?;
        Some((
            shown.workspace.clone(),
            shown.site.clone(),
            shown.project.clone(),
        ))
    }

    /// The id of the site sign-in the prompt shows.
    pub(super) fn shown_signin_id(&self) -> Option<u64> {
        self.signin_requests.first().map(|shown| shown.request)
    }

    /// The login fill the prompt shows, if it shows one.
    pub(super) fn shown_fill(&self) -> Option<(&SigninRequest, &LoginFillAsk)> {
        let shown = self.signin_requests.first()?;
        Some((shown, shown.fill.as_ref()?))
    }

    /// The login the person picked for the fill the prompt shows: the first
    /// saved one until they pick another.
    pub(super) fn picked_login(&self) -> Option<&str> {
        let (shown, fill) = self.shown_fill()?;
        match &self.fill_pick {
            Some((request, username)) if *request == shown.request => Some(username),
            _ => fill.usernames.first().map(String::as_str),
        }
    }

    pub(super) fn site_signins(&self) -> Option<&[SigninEntry]> {
        self.signins.as_deref()
    }
}

impl Shell {
    /// Answers `request` if it still waits and no answer is in flight.
    pub(super) fn answer_join_prompt(
        &mut self,
        request: u64,
        allow: bool,
        scope: Option<JoinScope>,
        cx: &mut Context<Self>,
    ) {
        let waits = |entry: &Request| entry.id == request && !entry.answering;
        let Some(at) = self.pairing.pending.iter().position(waits) else {
            return;
        };
        let answer = PairingCommand::Answer {
            request,
            allow,
            scope,
            own_space: self.pairing.pending[at].own_space,
            role: self.pairing.pending[at].role,
        };
        if self.send(answer, cx) {
            self.pairing.pending[at].answering = true;
        }
    }

    /// Allow (the default scope) or Deny from a notification or the menu,
    /// which may be about a workspace this window no longer has. Allow puts
    /// the agent where the question said, whatever the window's prompt has
    /// picked since.
    pub(super) fn answer_join_outside(
        &mut self,
        workspace: &str,
        (request, own_space): (u64, bool),
        allow: bool,
        cx: &mut Context<Self>,
    ) {
        if self.workspace.as_deref() != Some(workspace) {
            return;
        }
        let mut pending = self.pairing.pending.iter_mut();
        if let Some(entry) = pending.find(|entry| entry.id == request && !entry.answering) {
            entry.own_space = own_space;
            self.answer_join_prompt(request, allow, None, cx);
        }
    }

    /// Tells the menu bar which join requests it asks about. A new one
    /// (`request`) is asked there when `view.agent_open` shows no window, or
    /// the window is not on screen to show its prompt.
    pub(super) fn sync_joins(&mut self, request: Option<u64>, window: &Window, cx: &App) {
        if let Some(request) = request {
            let seen = chrome_view(window)
                .and_then(|view| view.window())
                .is_some_and(|native| native.isVisible());
            let setting = AgentOpen::read(self.preferences.as_deref());
            if setting != AgentOpen::ShowInactive || !seen {
                self.pairing.ask_outside(request);
            }
        }
        let workspace = self.workspace.as_deref().unwrap_or_default();
        menu_bar::set_joins(cx, self.pairing.asked_outside(workspace));
    }

    /// Picks where approving `request` puts the agent, while the prompt
    /// shows it: its project's own space, or this window.
    pub(super) fn pick_space(&mut self, request: u64, own_space: bool, cx: &mut Context<Self>) {
        if let Some(current) = self.pairing.pending.front_mut()
            && current.id == request
            && current.offers_project()
        {
            current.own_space = own_space;
            cx.notify();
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
        let place = |selector: &'static str, label, own_space| {
            let picked = joining.own_space == own_space;
            let button = Button::new((selector, request))
                .xsmall()
                .label(label)
                .selected(picked)
                .toggled(picked)
                .disabled(joining.answering)
                // As wide with the check as without, so neither moves.
                .min_w(theme::ui(108.))
                .on_click(cx.listener(move |shell, _, _, cx| {
                    shell.pick_space(request, own_space, cx);
                }));
            div()
                .debug_selector(move || selector.to_owned())
                .flex_shrink_0()
                .child(button.when(picked, |button| button.icon(IconName::Check)))
        };
        // A space belongs to a project and keeps its logins only where a
        // profile does: otherwise there is no choice.
        let places = (joining.offers_project() && super::profile::available()).then(|| {
            div()
                .flex()
                .items_center()
                .gap_1()
                .px_4()
                .pb_2()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child(div().flex_shrink_0().mr_1().child("Works in"))
                .child(place("join-window", "Your window", false))
                .child(place("join-space", "Its own space", true))
                .child(
                    div()
                        .ml_1()
                        .min_w_0()
                        .line_clamp(2)
                        .text_color(cx.theme().foreground)
                        .child(place_note(joining.own_space)),
                )
        });
        let bar = prompt_bar(
            cx,
            format!("{} wants to use this browser", joining.asker()),
            joining.project.clone(),
            "join-project",
        )
        .when(places.is_some(), |bar| bar.border_b_0());
        let bar = bar
            .child(button("deny-join", "Deny", false, None))
            .when(joining.offers_project(), |prompt| {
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
            );
        Some(
            div()
                .flex()
                .flex_col()
                .flex_shrink_0()
                .bg(cx.theme().muted)
                .when(places.is_some(), |prompt| {
                    prompt.border_b_1().border_color(cx.theme().border)
                })
                .child(bar)
                .children(places),
        )
    }

    /// Answers `request` if the prompt still shows it: with `scope`, or a
    /// denial with none.
    pub(super) fn answer_signin_prompt(
        &mut self,
        request: u64,
        scope: Option<SigninScope>,
        cx: &mut Context<Self>,
    ) {
        if self
            .pairing
            .signin_requests
            .first()
            .is_some_and(|shown| shown.request == request)
        {
            let username = self.pairing.picked_login().map(str::to_owned);
            let answer = PairingCommand::AnswerSignin {
                request,
                scope,
                username,
            };
            self.send(answer, cx);
        }
    }

    /// Picks `username` for the login fill `request` while the prompt shows
    /// it.
    pub(super) fn pick_login(&mut self, request: u64, username: &str, cx: &mut Context<Self>) {
        if self.pairing.shown_signin_id() == Some(request)
            && self
                .pairing
                .shown_fill()
                .is_some_and(|(_, fill)| fill.usernames.iter().any(|saved| saved == username))
        {
            self.pairing.fill_pick = Some((request, username.to_owned()));
            cx.notify();
        }
    }

    /// Asks whether an agent may use the person's sign-in to a site, or
    /// fill a saved login of it.
    pub(super) fn signin_prompt(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let asking = self.pairing.signin_requests.first()?;
        if asking.fill.is_some() {
            return self.fill_prompt(cx);
        }
        let request = asking.request;
        let button = |id, label, scope| {
            Button::new((id, request))
                .small()
                .label(label)
                .flex_shrink_0()
                .on_click(cx.listener(move |shell, _, _, cx| {
                    shell.answer_signin_prompt(request, scope, cx);
                }))
        };
        Some(
            prompt_bar(
                cx,
                format!(
                    "An agent in workspace {} wants your sign-in to {}",
                    asking.workspace, asking.site
                ),
                asking.project.clone(),
                "signin-project",
            )
            .child(button("deny-signin", "Deny", None))
            .when(asking.project.is_some(), |bar| {
                bar.child(button(
                    "allow-signin-project",
                    "Always for this project",
                    Some(SigninScope::Project),
                ))
            })
            .child(button(
                "allow-signin-site",
                "Always for this site",
                Some(SigninScope::Site),
            ))
            .child(
                button(
                    "allow-signin",
                    "Allow this time",
                    Some(SigninScope::ThisTime),
                )
                .primary(),
            )
            .into_any_element(),
        )
    }

    /// Asks whether an agent may fill a saved login into a page: the agent,
    /// the project it reported and the site, a pick among several saved
    /// logins, and the scopes unless an earlier approval already covers it.
    fn fill_prompt(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (asking, fill) = self.pairing.shown_fill()?;
        let request = asking.request;
        let picked = self.pairing.picked_login().map(str::to_owned);
        let button = |id, label, scope| {
            Button::new((id, request))
                .small()
                .label(label)
                .flex_shrink_0()
                .on_click(cx.listener(move |shell, _, _, cx| {
                    shell.answer_signin_prompt(request, scope, cx);
                }))
        };
        let logins = (fill.usernames.len() > 1).then(|| {
            div()
                .flex()
                .flex_wrap()
                .gap_1()
                .children(fill.usernames.iter().enumerate().map(|(index, username)| {
                    let chosen = picked.as_deref() == Some(username.as_str());
                    let pick = username.clone();
                    Button::new(SharedString::from(format!("pick-login-{request}-{index}")))
                        .xsmall()
                        .label(username.clone())
                        .selected(chosen)
                        .on_click(cx.listener(move |shell, _, _, cx| {
                            shell.pick_login(request, &pick, cx);
                        }))
                }))
        });
        let title = match fill.field {
            LoginField::Password => format!(
                "{} wants to fill a saved login on {}",
                fill.name, asking.site
            ),
            LoginField::Username => format!(
                "{} wants to fill your username on {} now, and the password on the next page",
                fill.name, asking.site
            ),
        };
        let bar = prompt_bar(cx, title, asking.project.clone(), "signin-project")
            .when_some(logins, |bar, logins| bar.child(logins))
            .child(button("deny-signin", "Deny", None));
        Some(
            match fill.approved {
                // An earlier approval covers it: only the pick is open.
                Some(approved) => {
                    bar.child(button("allow-signin", "Fill", Some(approved)).primary())
                }
                None => bar
                    .when(asking.project.is_some(), |bar| {
                        bar.child(button(
                            "allow-signin-project",
                            "Always on any site for this project",
                            Some(SigninScope::Project),
                        ))
                    })
                    .child(button(
                        "allow-signin-site",
                        "Always for this site",
                        Some(SigninScope::Site),
                    ))
                    .child(
                        button(
                            "allow-signin",
                            "Allow this time",
                            Some(SigninScope::ThisTime),
                        )
                        .primary(),
                    ),
            }
            .into_any_element(),
        )
    }

    /// Opens the list of approved agents and sign-ins, empty until fresh
    /// ones arrive.
    pub(super) fn manage_approved_agents(&mut self, cx: &mut Context<Self>) {
        if self.send(PairingCommand::ListGrants, cx) {
            self.send(PairingCommand::ListSignins, cx);
            self.pairing.show_grants();
        }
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
        let (empty, grants, signins) =
            match (self.pairing.grants.as_deref(), self.pairing.site_signins()) {
                (None, _) | (_, None) => (Some("Loading approved agents…"), &[][..], &[][..]),
                (Some([]), Some([])) => (Some("No agents have been approved."), &[][..], &[][..]),
                (Some(grants), Some(signins)) => (None, grants, signins),
            };
        let marked = grants.iter().any(|entry| entry.mark.is_some());
        let rows = grants
            .iter()
            .map(|entry| {
                (
                    format!("revoke-{}", entry.grant),
                    entry.mark.as_ref(),
                    entry.name.clone(),
                    grant_lasts(entry),
                    PairingCommand::Revoke(entry.grant.clone()),
                )
            })
            .chain(signins.iter().map(|entry| {
                (
                    format!("revoke-signin-{}", entry.approval),
                    None,
                    signin_title(entry),
                    signin_lasts(entry),
                    PairingCommand::RevokeSignin(entry.approval.clone()),
                )
            }));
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
                        .max_h(theme::ui(144.))
                        .overflow_y_scroll()
                        .children(rows.map(|(id, mark, title, lasts, revoke)| {
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .py_1()
                                // Every row keeps the chip's place, so names align.
                                .when(marked, |row| {
                                    let place = || div().w(theme::ui(AGENT_CHIP)).flex_shrink_0();
                                    row.child(mark.map_or_else(place, agent_chip))
                                })
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .child(div().truncate().child(title))
                                        .child(
                                            div()
                                                .text_sm()
                                                .truncate()
                                                .text_color(cx.theme().muted_foreground)
                                                .child(lasts),
                                        ),
                                )
                                .child(Button::new(id).small().label("Revoke").on_click(
                                    cx.listener(move |shell, _, _, cx| {
                                        shell.send(revoke.clone(), cx);
                                    }),
                                ))
                        })),
                ),
        )
    }
}

/// The banner the join and sign-in prompts share: a `title`, the `project`
/// the agent reported, and room for the caller's buttons.
fn prompt_bar(
    cx: &App,
    title: String,
    project: Option<String>,
    project_selector: &'static str,
) -> Div {
    div()
        .flex()
        // The buttons go under the question before they squeeze it.
        .flex_wrap()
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
                .min_w(theme::ui(240.))
                .child(div().line_clamp(2).child(title))
                .when_some(project, |text, project| {
                    text.child(
                        div()
                            .text_sm()
                            .truncate()
                            .text_color(cx.theme().muted_foreground)
                            .debug_selector(|| project_selector.to_owned())
                            .child(format!("Project: {project}")),
                    )
                }),
        )
}

/// The allow button's label: in a profile window it lasts this time.
fn allow_label(profile: bool) -> &'static str {
    if profile { "Allow this time" } else { "Allow" }
}

/// What an agent reaches in this window or in its project's own space.
fn place_note(own_space: bool) -> &'static str {
    if own_space {
        "It cannot use yours. The project keeps its own tabs and logins."
    } else {
        "It can use your tabs and the sites you are signed in to."
    }
}

/// How long an approved agent may stay, and in which place, for the
/// approved-agents list.
fn grant_lasts(entry: &GrantEntry) -> String {
    let lasts = match (entry.scope, entry.project.as_deref()) {
        (Some(JoinScope::Project), Some(project)) => format!("Always for {project}"),
        (Some(JoinScope::ThisTime), Some(project)) => format!("This time, for {project}"),
        (Some(JoinScope::ThisTime), None) => "This time".into(),
        _ => "Until revoked".into(),
    };
    if entry.own_space {
        format!("{lasts} · Own space")
    } else if entry.role == JoinRole::Feature {
        format!("{lasts} · Feature")
    } else if entry.role == JoinRole::App {
        format!("{lasts} · App")
    } else {
        lasts
    }
}

/// What a site sign-in approval is for, for the approved-agents list.
fn signin_title(entry: &SigninEntry) -> String {
    match (entry.kind, entry.site.as_deref()) {
        (SigninKind::LoginFill, Some(site)) => format!("Saved login fill on {site}"),
        (SigninKind::LoginFill, None) => match entry.project.as_deref() {
            Some(project) => format!("Saved login fill on any site for {project}"),
            None => "Saved login fill on any site".into(),
        },
        (_, Some(site)) => format!("Sign-in to {site}"),
        (_, None) => "Sign-in to any site".into(),
    }
}

/// How long it lasts and whose it is.
fn signin_lasts(entry: &SigninEntry) -> String {
    match (entry.scope, entry.project.as_deref()) {
        (SigninScope::Project, Some(project)) => format!("Always for {project}"),
        (SigninScope::Project, None) => "Always for a project".into(),
        (SigninScope::Site, _) => format!("Always for this site · {}", entry.workspace),
        (SigninScope::ThisTime, _) => format!("This time · {}", entry.workspace),
        (SigninScope::Unknown, _) => "Until revoked".into(),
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
            own_space: false,
            role: JoinRole::Agent,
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
            own_space: false,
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
            own_space: false,
            mark: None,
            role: JoinRole::Agent,
            tab: None,
            connected: false,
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
        let own_space = GrantEntry {
            own_space: true,
            ..entry(project, Some("/p"))
        };
        assert_eq!(grant_lasts(&own_space), "Always for /p · Own space");
        assert_eq!(allow_label(true), "Allow this time");
    }

    /// #528: the person sees that a feature asks, and is offered neither
    /// "always for this project" nor a space for it.
    #[test]
    fn a_feature_request_names_its_role() {
        let mut ui = PairingUi::default();
        for (request, role) in [(1, JoinRole::Agent), (2, JoinRole::Feature)] {
            ui.update(PairingUpdate::Requested {
                request,
                name: "Bug reporter".into(),
                project: Some("/work/app".into()),
                own_space: false,
                role,
            });
        }
        let (agent, feature) = (&ui.pending[0], &ui.pending[1]);
        assert_eq!(agent.asker(), "Bug reporter");
        assert!(agent.offers_project());
        assert_eq!(feature.asker(), "The feature Bug reporter");
        assert!(!feature.offers_project());
        ui.pending.iter_mut().for_each(|r| r.outside = Some(false));
        let alerts = ui.asked_outside("w1");
        assert_eq!(
            alerts[1].text,
            "The feature Bug reporter wants to use this browser"
        );

        let entry = GrantEntry {
            grant: "g1".into(),
            name: "Bug reporter".into(),
            scope: None,
            project: None,
            own_space: false,
            mark: None,
            role: JoinRole::Feature,
            tab: None,
            connected: false,
        };
        assert_eq!(grant_lasts(&entry), "Until revoked · Feature");
    }

    #[test]
    fn reopening_the_agent_list_waits_for_fresh_grants() {
        let mut ui = PairingUi::default();
        ui.update(PairingUpdate::Grants(vec![GrantEntry {
            grant: "g1".into(),
            name: "old".into(),
            scope: None,
            project: None,
            own_space: false,
            mark: None,
            role: JoinRole::Agent,
            tab: None,
            connected: false,
        }]));
        ui.show_grants();
        assert!(ui.grants.is_none());
    }
}
