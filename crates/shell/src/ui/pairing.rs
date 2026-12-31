//! Who may use this browser: the prompts for an agent that wants to join, use
//! a sign-in or fill a saved login, the notice that one joined, and the list
//! of what the person approved.

use std::collections::VecDeque;
use std::time::Duration;

use clast_browser_sdk::{
    GrantEntry, JoinRole, JoinScope, LoginField, SigninEntry, SigninKind, SigninScope,
};
use gpui::{
    AnyElement, App, ClickEvent, Context, Div, EventEmitter, SharedString, Task, Window, div,
    prelude::*,
};
use gpui_component::{
    ActiveTheme as _, Disableable as _, IconName, Selectable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
};

use super::sessions::{AGENT_CHIP, agent_chip};
use super::theme;
use crate::alerts::{Alert, Named};

/// What the view asks its window for.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum PairingAsk {
    /// Answers a join request. The view shows it as answered until it ends
    /// or [`PairingView::unanswered`] is told that the window could not ask.
    Answer {
        request: u64,
        allow: bool,
        /// Absent with `allow`: the service's default, "this time" in a
        /// profile window.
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

/// What the window tells the view.
pub(crate) enum PairingUpdate {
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

/// A site sign-in or login fill that waits for the person.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SigninRequest {
    pub request: u64,
    pub workspace: String,
    pub site: String,
    /// What the agent reported; untrusted.
    pub project: Option<String>,
    /// Set for an agent's request to fill a saved login rather than to
    /// copy the site's cookies.
    pub fill: Option<LoginFillAsk>,
}

/// What a login fill request adds to a [`SigninRequest`].
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct LoginFillAsk {
    /// The agent's name, as it joined.
    pub name: String,
    /// The saved logins for the page's origin: the person picks one.
    pub usernames: Vec<String>,
    /// An earlier approval covers the fill; only the pick is open.
    pub approved: Option<SigninScope>,
    /// What is filled: a password, or only the username of a first step.
    pub field: LoginField,
}

/// How long the notice that an agent joined stays.
pub(crate) const JOINED_NOTICE_FOR: Duration = Duration::from_secs(5);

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

/// The view draws nothing while no agent asks or joined and the list is
/// closed.
pub(crate) struct PairingView {
    /// A project's own space keeps its logins on this system: only then can
    /// the person pick one.
    spaces: bool,
    pending: VecDeque<Request>,
    managing: bool,
    grants: Option<Vec<GrantEntry>>,
    signin_requests: Vec<SigninRequest>,
    /// The login the person picked for the login fill the prompt shows,
    /// with that request's id; the first one until they pick.
    fill_pick: Option<(u64, String)>,
    signins: Option<Vec<SigninEntry>>,
    /// The latest notice that an agent joined, and what clears it.
    joined: Option<(SharedString, Task<()>)>,
    profile: bool,
}

impl EventEmitter<PairingAsk> for PairingView {}

impl PairingView {
    pub fn new(spaces: bool) -> Self {
        Self {
            spaces,
            pending: VecDeque::new(),
            managing: false,
            grants: None,
            signin_requests: Vec::new(),
            fill_pick: None,
            signins: None,
            joined: None,
            profile: false,
        }
    }

    /// Forgets what belongs to the connection that ended.
    pub fn disconnect(&mut self, cx: &mut Context<Self>) {
        *self = Self::new(self.spaces);
        cx.notify();
    }

    /// Applies an update; returns an error to show the person, if any.
    pub fn update(&mut self, update: PairingUpdate, cx: &mut Context<Self>) -> Option<String> {
        cx.notify();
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
                self.unanswered(request, cx);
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
                let notice = match project {
                    Some(project) if own_space => {
                        format!("{name} works in its own space for {project}")
                    }
                    Some(project) => format!("{name} joined this browser for {project}"),
                    None => format!("{name} joined this browser"),
                };
                let clear = cx.spawn(async move |view, cx| {
                    cx.background_executor().timer(JOINED_NOTICE_FOR).await;
                    let _ = view.update(cx, |view: &mut Self, cx| {
                        view.joined = None;
                        cx.notify();
                    });
                });
                self.joined = Some((notice.into(), clear));
                // An open approved-agents list shows the new grant.
                if self.managing {
                    cx.emit(PairingAsk::ListGrants);
                }
            }
            PairingUpdate::Profile(profile) => self.profile = profile,
        }
        None
    }

    /// The answer to `request` did not get through: it can be answered again.
    pub fn unanswered(&mut self, request: u64, cx: &mut Context<Self>) {
        if let Some(entry) = self.pending.iter_mut().find(|entry| entry.id == request) {
            entry.answering = false;
            cx.notify();
        }
    }

    /// Answers `request` if it still waits and no answer is in flight.
    #[must_use]
    pub fn answer(
        &mut self,
        request: u64,
        allow: bool,
        scope: Option<JoinScope>,
        cx: &mut Context<Self>,
    ) -> Option<PairingAsk> {
        let waits = |entry: &&mut Request| entry.id == request && !entry.answering;
        let entry = self.pending.iter_mut().find(waits)?;
        entry.answering = true;
        cx.notify();
        Some(PairingAsk::Answer {
            request,
            allow,
            scope,
            own_space: entry.own_space,
            role: entry.role,
        })
    }

    /// Allow (the default scope) or Deny from outside the window. Allow puts
    /// the agent where the question said, whatever the window's prompt has
    /// picked since.
    #[must_use]
    pub fn answer_outside(
        &mut self,
        (request, own_space): (u64, bool),
        allow: bool,
        cx: &mut Context<Self>,
    ) -> Option<PairingAsk> {
        let waits = |entry: &&mut Request| entry.id == request && !entry.answering;
        self.pending.iter_mut().find(waits)?.own_space = own_space;
        self.answer(request, allow, None, cx)
    }

    /// Picks where approving `request` puts the agent, while the prompt
    /// shows it: its project's own space, or this window.
    pub fn pick_space(&mut self, request: u64, own_space: bool, cx: &mut Context<Self>) {
        if let Some(current) = self.pending.front_mut()
            && current.id == request
            && current.offers_project()
        {
            current.own_space = own_space;
            cx.notify();
        }
    }

    /// Asks request `id` outside the window too.
    pub fn ask_outside(&mut self, id: u64) {
        if let Some(request) = self.pending.iter_mut().find(|request| request.id == id) {
            request.outside = Some(request.own_space);
        }
    }

    /// The requests asked outside the window of `workspace`.
    pub fn asked_outside(&self, (workspace, made): Named<'_>) -> Vec<Alert> {
        self.pending
            .iter()
            .filter_map(|request| {
                let (own_space, project) = (request.outside?, request.project.clone());
                let join = (request.id, own_space);
                Some(Alert::join(
                    (workspace.to_owned(), made),
                    join,
                    &request.asker(),
                    project,
                ))
            })
            .collect()
    }

    /// The id of the request the prompt shows.
    pub fn shown_join_id(&self) -> Option<u64> {
        self.pending.front().map(|request| request.id)
    }

    /// The request the prompt shows: its name and reported project.
    pub fn shown_request(&self) -> Option<(String, Option<String>)> {
        let shown = self.pending.front()?;
        Some((shown.name.clone(), shown.project.clone()))
    }

    /// Opens the approved-agents list, empty until fresh grants arrive.
    pub fn show_grants(&mut self, cx: &mut Context<Self>) {
        self.managing = true;
        self.grants = None;
        self.signins = None;
        cx.notify();
    }

    /// The site sign-in the prompt shows: the agent's workspace, the site
    /// and the project it reported.
    pub fn shown_signin(&self) -> Option<(String, String, Option<String>)> {
        let shown = self.signin_requests.first()?;
        Some((
            shown.workspace.clone(),
            shown.site.clone(),
            shown.project.clone(),
        ))
    }

    /// The id of the site sign-in the prompt shows.
    pub fn shown_signin_id(&self) -> Option<u64> {
        self.signin_requests.first().map(|shown| shown.request)
    }

    /// The login fill the prompt shows, if it shows one.
    pub fn shown_fill(&self) -> Option<(&SigninRequest, &LoginFillAsk)> {
        let shown = self.signin_requests.first()?;
        Some((shown, shown.fill.as_ref()?))
    }

    /// The login the person picked for the fill the prompt shows: the first
    /// saved one until they pick another.
    fn picked_login(&self) -> Option<&str> {
        let (shown, fill) = self.shown_fill()?;
        match &self.fill_pick {
            Some((request, username)) if *request == shown.request => Some(username),
            _ => fill.usernames.first().map(String::as_str),
        }
    }

    pub fn site_signins(&self) -> Option<&[SigninEntry]> {
        self.signins.as_deref()
    }

    /// Answers `request` if the prompt still shows it: with `scope`, or a
    /// denial with none.
    #[must_use]
    pub fn answer_signin(&self, request: u64, scope: Option<SigninScope>) -> Option<PairingAsk> {
        (self.shown_signin_id() == Some(request)).then(|| PairingAsk::AnswerSignin {
            request,
            scope,
            username: self.picked_login().map(str::to_owned),
        })
    }

    /// Picks `username` for the login fill `request` while the prompt shows
    /// it.
    pub fn pick_login(&mut self, request: u64, username: &str, cx: &mut Context<Self>) {
        if self
            .shown_fill()
            .is_some_and(|(shown, fill)| shown.request == request && saved(fill, username))
        {
            self.fill_pick = Some((request, username.to_owned()));
            cx.notify();
        }
    }

    fn ask(ask: Option<PairingAsk>, cx: &mut Context<Self>) {
        if let Some(ask) = ask {
            cx.emit(ask);
        }
    }

    fn join_prompt(&self, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        let joining = self.pending.front()?;
        let request = joining.id;
        let button = |id, label, allow, scope| {
            Button::new((id, request))
                .small()
                .label(label)
                .disabled(joining.answering)
                .flex_shrink_0()
                .on_click(cx.listener(move |view, _, _, cx| {
                    let answer = view.answer(request, allow, scope, cx);
                    Self::ask(answer, cx);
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
                .on_click(cx.listener(move |view, _, _, cx| {
                    view.pick_space(request, own_space, cx);
                }));
            div()
                .debug_selector(move || selector.to_owned())
                .flex_shrink_0()
                .child(button.when(picked, |button| button.icon(IconName::Check)))
        };
        // A space belongs to a project and keeps its logins only where a
        // profile does: otherwise there is no choice.
        let places = (joining.offers_project() && self.spaces).then(|| {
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
                    .child(button("allow-join", allow_label(self.profile), true, None).primary()),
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

    /// Asks whether an agent may use the person's sign-in to a site, or
    /// fill a saved login of it.
    fn signin_prompt(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let asking = self.signin_requests.first()?;
        if let Some(fill) = &asking.fill {
            return Some(self.fill_prompt(asking, fill, cx));
        }
        let button = |id, label, scope| signin_button(asking.request, id, label, scope, cx);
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
    fn fill_prompt(
        &self,
        asking: &SigninRequest,
        fill: &LoginFillAsk,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let request = asking.request;
        let picked = self.picked_login();
        let button = |id, label, scope| signin_button(request, id, label, scope, cx);
        let logins = (fill.usernames.len() > 1).then(|| {
            div()
                .flex()
                .flex_wrap()
                .gap_1()
                .children(fill.usernames.iter().enumerate().map(|(index, username)| {
                    let pick = username.clone();
                    Button::new(SharedString::from(format!("pick-login-{request}-{index}")))
                        .xsmall()
                        .label(username.clone())
                        .selected(picked == Some(username.as_str()))
                        .on_click(cx.listener(move |view, _, _, cx| {
                            view.pick_login(request, &pick, cx);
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
        match fill.approved {
            // An earlier approval covers it: only the pick is open.
            Some(approved) => bar.child(button("allow-signin", "Fill", Some(approved)).primary()),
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
        .into_any_element()
    }

    /// A short line naming the agent that joined; it asks nothing.
    fn join_notice(&self, cx: &App) -> Option<impl IntoElement + use<>> {
        let (notice, _) = self.joined.as_ref()?;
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

    fn approved_agents(&self, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        if !self.managing {
            return None;
        }
        let (empty, grants, signins) = match (self.grants.as_deref(), self.site_signins()) {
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
                    PairingAsk::Revoke(entry.grant.clone()),
                )
            })
            .chain(signins.iter().map(|entry| {
                (
                    format!("revoke-signin-{}", entry.approval),
                    None,
                    signin_title(entry),
                    signin_lasts(entry),
                    PairingAsk::RevokeSignin(entry.approval.clone()),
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
                                .on_click(cx.listener(|view, _, _, cx| {
                                    view.managing = false;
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
                                    cx.listener(move |_, _: &ClickEvent, _, cx| {
                                        cx.emit(revoke.clone())
                                    }),
                                ))
                        })),
                ),
        )
    }
}

impl Render for PairingView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .children(self.join_prompt(cx))
            .children(self.signin_prompt(cx))
            .children(self.join_notice(cx))
            .children(self.approved_agents(cx))
    }
}

fn saved(fill: &LoginFillAsk, username: &str) -> bool {
    fill.usernames.iter().any(|saved| saved == username)
}

/// A button that answers the sign-in or login fill `request`.
fn signin_button(
    request: u64,
    id: &'static str,
    label: &'static str,
    scope: Option<SigninScope>,
    cx: &Context<PairingView>,
) -> Button {
    Button::new((id, request))
        .small()
        .label(label)
        .flex_shrink_0()
        .on_click(cx.listener(move |view, _, _, cx| {
            PairingView::ask(view.answer_signin(request, scope), cx);
        }))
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
    use std::cell::RefCell;
    use std::rc::Rc;

    use gpui::{Entity, Modifiers, TestAppContext, VisualTestContext};
    use gpui_component::Root;

    use super::*;

    type Asks = Rc<RefCell<Vec<PairingAsk>>>;

    fn open(cx: &mut TestAppContext) -> (Entity<PairingView>, Asks, &mut VisualTestContext) {
        cx.update(crate::ui::init);
        let asks = Asks::default();
        let heard = asks.clone();
        let mut opened = None;
        let (_, window) = cx.add_window_view(|window, cx| {
            let view = cx.new(|_| PairingView::new(true));
            cx.subscribe(&view, move |_, _, ask: &PairingAsk, _| {
                heard.borrow_mut().push(ask.clone());
            })
            .detach();
            opened = Some(view.clone());
            Root::new(view, window, cx)
        });
        (opened.unwrap(), asks, window)
    }

    fn update(view: &Entity<PairingView>, update: PairingUpdate, cx: &mut VisualTestContext) {
        let shown = view.update(cx, |view, cx| view.update(update, cx));
        assert_eq!(shown, None);
        cx.run_until_parked();
    }

    fn requested(request: u64, project: Option<&str>, role: JoinRole) -> PairingUpdate {
        PairingUpdate::Requested {
            request,
            name: "Bug reporter".into(),
            project: project.map(str::to_owned),
            own_space: false,
            role,
        }
    }

    fn grant(name: &str) -> GrantEntry {
        GrantEntry {
            grant: "g1".into(),
            name: name.into(),
            scope: None,
            project: None,
            own_space: false,
            mark: None,
            role: JoinRole::Agent,
            tab: None,
            connected: false,
        }
    }

    fn click(window: &mut VisualTestContext, selector: &'static str) {
        let at = window.debug_bounds(selector).expect(selector).center();
        window.simulate_click(at, Modifiers::none());
        window.run_until_parked();
    }

    #[gpui::test]
    fn an_answer_goes_once_until_it_did_not_get_through(cx: &mut TestAppContext) {
        let (view, asks, window) = open(cx);
        update(&view, requested(3, Some("/work"), JoinRole::Agent), window);
        click(window, "join-space");
        let answer = [PairingAsk::Answer {
            request: 3,
            allow: true,
            scope: None,
            own_space: true,
            role: JoinRole::Agent,
        }];
        click(window, "allow-join");
        click(window, "allow-join");
        assert_eq!(asks.take(), answer);
        // The service refused it, or the window could not ask.
        view.update(window, |view, cx| {
            let failed = PairingUpdate::AnswerFailed {
                request: 3,
                message: "busy".into(),
            };
            assert_eq!(view.update(failed, cx).as_deref(), Some("busy"));
        });
        window.run_until_parked();
        click(window, "allow-join");
        assert_eq!(asks.take(), answer);
        view.update(window, |view, cx| view.unanswered(3, cx));
        window.run_until_parked();
        click(window, "allow-join");
        assert_eq!(asks.take(), answer);
        update(&view, PairingUpdate::Ended(3), window);
        assert!(window.debug_bounds("allow-join").is_none());
    }

    /// A notification says where the agent goes. The person may have picked
    /// another place in the prompt since.
    #[gpui::test]
    fn an_answer_from_outside_keeps_the_place_it_was_asked_for(cx: &mut TestAppContext) {
        let (view, _, window) = open(cx);
        update(&view, requested(3, Some("/work"), JoinRole::Agent), window);
        view.update(window, |view, cx| {
            view.pick_space(3, true, cx);
            assert_eq!(view.answer_outside((4, false), true, cx), None);
            let answer = view.answer_outside((3, false), true, cx);
            assert!(matches!(
                answer,
                Some(PairingAsk::Answer {
                    own_space: false,
                    ..
                })
            ));
            assert_eq!(view.answer_outside((3, false), false, cx), None);
        });
    }

    #[gpui::test]
    fn a_join_notice_clears_only_itself(cx: &mut TestAppContext) {
        let (view, asks, window) = open(cx);
        let joined = |name: &str, project: Option<&str>| PairingUpdate::Joined {
            name: name.into(),
            project: project.map(str::to_owned),
            own_space: false,
        };
        let notice = |cx: &VisualTestContext| {
            let joined = cx.read(|cx| view.read(cx).joined.as_ref().map(|(n, _)| n.clone()));
            joined.map(|notice| notice.to_string())
        };
        update(&view, joined("first", None), window);
        window.executor().advance_clock(JOINED_NOTICE_FOR / 2);
        update(&view, joined("second", Some("/work/app")), window);
        window.executor().advance_clock(JOINED_NOTICE_FOR / 2);
        window.run_until_parked();
        let second = "second joined this browser for /work/app";
        assert_eq!(notice(window).as_deref(), Some(second));
        window.executor().advance_clock(JOINED_NOTICE_FOR / 2);
        window.run_until_parked();
        assert_eq!(notice(window), None);
        assert_eq!(asks.take(), [], "the list is closed");
    }

    #[test]
    fn the_agent_list_says_how_long_each_grant_lasts() {
        let entry = |scope, project: Option<&str>| GrantEntry {
            scope,
            project: project.map(str::to_owned),
            ..grant("agent")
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
    #[gpui::test]
    fn a_feature_request_names_its_role(cx: &mut TestAppContext) {
        let (view, _, window) = open(cx);
        for (request, role) in [(1, JoinRole::Agent), (2, JoinRole::Feature)] {
            update(&view, requested(request, Some("/work/app"), role), window);
        }
        assert!(window.debug_bounds("allow-join-project").is_some());
        assert!(window.debug_bounds("join-space").is_some());
        let alerts = view.update(window, |view, _| {
            assert_eq!(view.pending[0].asker(), "Bug reporter");
            assert_eq!(view.pending[1].asker(), "The feature Bug reporter");
            assert_eq!(view.asked_outside(("w1", None)).len(), 0);
            view.ask_outside(1);
            view.ask_outside(2);
            view.asked_outside(("w1", None))
        });
        assert_eq!(
            alerts[1].text,
            "The feature Bug reporter wants to use this browser"
        );
        update(&view, PairingUpdate::Ended(1), window);
        assert!(window.debug_bounds("allow-join").is_some());
        assert!(window.debug_bounds("allow-join-project").is_none());
        assert!(window.debug_bounds("join-space").is_none());

        let feature = GrantEntry {
            role: JoinRole::Feature,
            ..grant("Bug reporter")
        };
        assert_eq!(grant_lasts(&feature), "Until revoked · Feature");
    }

    #[gpui::test]
    fn the_agent_list_opens_with_fresh_grants_only(cx: &mut TestAppContext) {
        let (view, asks, window) = open(cx);
        update(&view, PairingUpdate::Grants(vec![grant("old")]), window);
        view.update(window, |view, cx| {
            view.show_grants(cx);
            assert!(view.grants.is_none());
        });
        let joined = PairingUpdate::Joined {
            name: "new".into(),
            project: None,
            own_space: false,
        };
        update(&view, joined, window);
        assert_eq!(asks.take(), [PairingAsk::ListGrants]);
        view.update(window, |view, cx| {
            view.disconnect(cx);
            assert!(!view.managing && view.joined.is_none());
        });
    }

    /// The login the person picked goes with the answer, for the request
    /// they picked it for.
    #[gpui::test]
    fn a_login_fill_gets_the_login_picked_for_it(cx: &mut TestAppContext) {
        let (view, _, window) = open(cx);
        let fill = |request| SigninRequest {
            request,
            workspace: "w1".into(),
            site: "example.com".into(),
            project: None,
            fill: Some(LoginFillAsk {
                name: "agent".into(),
                usernames: vec!["ada".into(), "grace".into()],
                approved: None,
                field: LoginField::Password,
            }),
        };
        let requests = PairingUpdate::SigninRequests(vec![fill(4), fill(5)]);
        update(&view, requests, window);
        let answered = |view: &PairingView, request| {
            let answer = view.answer_signin(request, Some(SigninScope::Site));
            answer.map(|answer| match answer {
                PairingAsk::AnswerSignin { username, .. } => username.unwrap(),
                other => panic!("{other:?}"),
            })
        };
        view.update(window, |view, cx| {
            view.pick_login(4, "nobody", cx);
            view.pick_login(5, "grace", cx);
            assert_eq!(answered(view, 4).as_deref(), Some("ada"));
            view.pick_login(4, "grace", cx);
            assert_eq!(answered(view, 4).as_deref(), Some("grace"));
            assert_eq!(answered(view, 5), None, "the prompt shows another");
        });
        update(&view, PairingUpdate::SigninRequests(vec![fill(5)]), window);
        view.update(window, |view, _| {
            assert_eq!(answered(view, 5).as_deref(), Some("ada"));
        });
    }
}
