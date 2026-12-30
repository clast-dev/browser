//! Running the browser for the person (feature `browser`): sessions, history
//! and settings, letting agents, features and apps in, and watching or
//! driving their tabs.

use crate::host::BrowserApp;
use crate::{
    AppAnswer, Client, DevServerProject, DriveInput, Error, ErrorBody, ErrorCode, Event,
    GrantEntry, HistoryEntry, JoinGrant, JoinRole, JoinScope, Op, Popup, Press, ProfileHost, Reply,
    Result, Screenshot, SecretValue, SessionInfo, Stats, StreamTransport, Tab, TabSummary,
    WaitingSession, Watch, WatchedDialogState, WorkspaceGrant, settings, unexpected,
};

/// A connection that answers a workspace's downloads and file pickers.
/// Dropping it unregisters the app.
pub struct AppHost {
    transport: StreamTransport,
    events: std::collections::VecDeque<Event>,
}

impl AppHost {
    /// Register the owner for a named session, or a host or app grant for
    /// its own workspace. Use a dedicated connection.
    pub async fn attach(mut client: Client, session: Option<&str>) -> Result<Self> {
        if let Some(mux) = client.stream_client()? {
            return mux.attach_app(session).await;
        }
        client
            .done(Op::AttachApp {
                session: session.map(str::to_owned),
            })
            .await?;
        Ok(Self {
            transport: StreamTransport::V3(client.into_sequential()),
            events: Default::default(),
        })
    }

    pub(super) fn multiplexed(stream: crate::MuxStream) -> Self {
        Self {
            transport: StreamTransport::V4(stream),
            events: Default::default(),
        }
    }

    /// The next [`Event::AppRequested`], [`Event::AppRequestEnded`] or
    /// [`Event::AppDownloadEnded`].
    /// Cancellation safe.
    pub async fn next(&mut self) -> Result<Option<Event>> {
        if let Some(event) = self.events.pop_front() {
            return Ok(Some(event));
        }
        self.transport.next_event().await
    }

    /// Answer an open request. The first valid answer counts.
    pub async fn answer(&mut self, request: u64, answer: AppAnswer) -> Result<()> {
        self.send(request, answer, false).await
    }

    /// Save a download at `path`, and let the workspace's agents read that path
    /// once the file is there ([`Client::list_downloads`]). A service without
    /// that call saves the file and shares nothing.
    pub async fn save_for_agents(
        &mut self,
        request: u64,
        path: SecretValue,
        replace: bool,
    ) -> Result<()> {
        let answer = AppAnswer::Save { path, replace };
        self.send(request, answer, true).await
    }

    async fn send(&mut self, request: u64, answer: AppAnswer, share_path: bool) -> Result<()> {
        let op = Op::AnswerAppRequest {
            request,
            answer,
            share_path,
        };
        self.transport.exchange(op, &mut self.events).await
    }

    /// Leave open and new requests to other apps, or without one to a refusal,
    /// and go on hearing how approved downloads end.
    pub async fn stop_answering(&mut self) -> Result<()> {
        self.transport
            .exchange(Op::DetachApp, &mut self.events)
            .await
    }

    /// Unregister. On v4, wait for the service to end the stream.
    pub async fn close(self) -> Result<()> {
        self.transport.close().await
    }
}

/// A code to hand to an agent, with its expiry in Unix milliseconds.
pub struct TabShare {
    pub code: String,
    pub expires_at: u64,
    /// How many drafts the agent gets with the claim; 0 from
    /// [`Browser::share_tab`].
    pub notes: u64,
}

impl std::fmt::Debug for TabShare {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TabShare")
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

impl Watch {
    /// The owner or the session's app grant opens a live view of `tab` in the
    /// headless session `session` (#9), on `client`'s connection.
    /// [`Watch::next`] returns the tab's viewport each time the page changes,
    /// at most `view.watch_fps` times a second (`view.drive_fps` while
    /// [`Browser::drive`] drives it); a frame not read in time is replaced by
    /// a newer one. The agent keeps working in the tab, and the session does
    /// not settle while watched. Dropping the [`Watch`] unwatches. A hosted
    /// session answers [`ErrorCode::Unsupported`].
    pub async fn open(mut client: Client, session: &str, tab: &Tab) -> Result<Watch> {
        if let Some(mux) = client.stream_client()? {
            return mux.watch(session, tab).await;
        }
        let op = Op::Watch {
            session: session.to_owned(),
            tab: tab.0.clone(),
        };
        client.done(op).await?;
        Ok(Watch(StreamTransport::V3(client.into_sequential())))
    }
}

impl ProfileHost {
    /// Owner only: registers `client`'s connection as the profile host, the
    /// app whose windows share the person's persistent browser profile. The
    /// registration lasts until the returned [`ProfileHost`] is dropped or
    /// the service goes away, with or without windows. One profile host at
    /// a time: while another is registered this answers
    /// [`ErrorCode::HostTaken`].
    pub async fn attach(mut client: Client) -> Result<ProfileHost> {
        if let Some(mux) = client.stream_client()? {
            return mux.attach_profile().await;
        }
        match client.request(Op::AttachProfile).await? {
            Reply::Profile { store } => Ok(ProfileHost {
                store,
                transport: StreamTransport::V3(client.into_sequential()),
                events: Default::default(),
            }),
            other => Err(unexpected(other)),
        }
    }
}

impl Client {
    /// The person's side of the browser, with the owner or host token.
    pub fn browser(&mut self) -> Browser<'_> {
        Browser(self)
    }
}

/// Whether the service does not know the operation `name`, as each of the two
/// protocols says it.
fn is_unknown(error: &Error, name: &str) -> bool {
    let (Error::Rejected(body) | Error::Service(body)) = error else {
        return false;
    };
    body.code == ErrorCode::BadRequest
        && (body.message == "unknown or malformed operation"
            || body.message.contains(&format!("unknown variant `{name}`")))
}

/// Acts for the person; from [`Client::browser`]. Each call uses the handle
/// up: `client.browser().issue_grant(..)`.
pub struct Browser<'a>(&'a mut Client);

impl Browser<'_> {
    /// Owner only: a hosted workspace for tabs this app lends to the service
    /// ([`Op::CreateLentWorkspace`]): it ends when the app's host connection
    /// does, and ending it leaves the tabs open.
    pub async fn create_lent_workspace(self) -> Result<WorkspaceGrant> {
        match self.0.request(Op::CreateLentWorkspace {}).await? {
            Reply::Workspace {
                workspace,
                token,
                host_token,
            } => Ok(WorkspaceGrant {
                workspace,
                token,
                host_token,
            }),
            other => Err(unexpected(other)),
        }
    }

    /// Owner only: a Chromium workspace for tabs of the person's own, with an
    /// empty `token`: no agent gets in. Its sign-ins stay on disk when it
    /// ends, for the next one. Keep a connection with its host token: the
    /// next call ends one that has none, and otherwise answers
    /// [`ErrorCode::Busy`](crate::ErrorCode::Busy). A service from before it
    /// answers [`ErrorCode::Unsupported`](crate::ErrorCode::Unsupported).
    pub async fn create_person_workspace(self) -> Result<WorkspaceGrant> {
        match self.0.request(Op::CreatePersonWorkspace {}).await {
            Ok(Reply::Workspace {
                workspace,
                token,
                host_token,
            }) => Ok(WorkspaceGrant {
                workspace,
                token,
                host_token,
            }),
            Ok(other) => Err(unexpected(other)),
            Err(error) if is_unknown(&error, "create_person_workspace") => {
                Err(Error::Service(ErrorBody {
                    code: ErrorCode::Unsupported,
                    message: "the running browser service is too old to keep the person's sign-ins"
                        .into(),
                }))
            }
            Err(error) => Err(error),
        }
    }

    /// Host only: sends `tab` to `url`, an HTTP or HTTPS address or
    /// `about:blank`, without driving it and without waiting for its page.
    /// [`ErrorCode::UnderHumanControl`](crate::ErrorCode::UnderHumanControl)
    /// means that the browser was not told to go there. A service from before
    /// it answers [`ErrorCode::Unsupported`](crate::ErrorCode::Unsupported),
    /// and the oldest close the connection with that.
    pub async fn start_load(self, tab: &Tab, url: &str) -> Result<()> {
        let op = Op::StartLoad {
            tab: tab.0.clone(),
            url: url.to_owned(),
        };
        match self.0.done(op).await {
            Err(error) if is_unknown(&error, "start_load") => Err(Error::Service(ErrorBody {
                code: ErrorCode::Unsupported,
                message: "the running browser service is too old to start a load".into(),
            })),
            sent => sent,
        }
    }

    /// Host only: creates a ten-minute, single-use code for `tab`.
    /// Copying again replaces the tab's previous unused code.
    pub async fn share_tab(self, tab: &Tab) -> Result<TabShare> {
        self.share(tab, false).await
    }

    /// Host only: like [`Self::share_tab`], and claiming the code also sends
    /// the drafts `tab` has now, so the agent finds them with its first
    /// [`list_notes`](crate::Notes::list_notes). If nobody claims it, they
    /// stay drafts. A service too old to do this answers
    /// [`ErrorCode::Unsupported`](crate::ErrorCode::Unsupported).
    pub async fn share_tab_with_notes(self, tab: &Tab) -> Result<TabShare> {
        self.share(tab, true).await
    }

    async fn share(self, tab: &Tab, notes: bool) -> Result<TabShare> {
        let op = Op::ShareTab {
            tab: tab.0.clone(),
            notes,
        };
        match self.0.request(op).await? {
            Reply::TabShared { notes: None, .. } if notes => {
                Err(crate::Error::Service(crate::ErrorBody {
                    code: crate::ErrorCode::Unsupported,
                    message: "the running browser service is too old to share a tab's notes".into(),
                }))
            }
            Reply::TabShared {
                code,
                expires_at,
                notes,
            } => Ok(TabShare {
                code: code.0,
                expires_at,
                notes: notes.unwrap_or_default(),
            }),
            other => Err(unexpected(other)),
        }
    }

    /// Host only: cancels the code for `tab` and disconnects its tab grant.
    pub async fn stop_sharing(self, tab: &Tab) -> Result<()> {
        self.0.done(Op::StopSharing { tab: tab.0.clone() }).await
    }

    /// Owner only: lets the feature or app `name` into workspace `session` with no
    /// request, where no window would answer one, such as on a server.
    /// Calling it is the approval. Its grant connects as
    /// [`Role::Feature`](crate::Role::Feature) or [`Role::App`](crate::Role::App)
    /// and lasts until revoked or
    /// the workspace ends. A workspace a window shows answers
    /// [`ErrorCode::Forbidden`](crate::ErrorCode::Forbidden); approve
    /// there instead.
    pub async fn issue_grant(self, session: &str, name: &str, role: JoinRole) -> Result<JoinGrant> {
        let op = Op::IssueGrant {
            session: session.to_owned(),
            name: name.to_owned(),
            role,
        };
        match self.0.request(op).await? {
            Reply::Joined {
                workspace,
                grant,
                token,
            } => Ok(JoinGrant {
                workspace,
                grant,
                token,
            }),
            other => Err(unexpected(other)),
        }
    }

    /// The grants that still work: with `session`, those of that workspace
    /// (owner only); without, the host's approved ones.
    pub async fn grants(self, session: Option<&str>) -> Result<Vec<GrantEntry>> {
        let op = Op::ListGrants {
            session: session.map(str::to_owned),
        };
        match self.0.request(op).await? {
            Reply::Grants { grants } => Ok(grants),
            other => Err(unexpected(other)),
        }
    }

    /// Ends `grant` and closes its connections: with `session`, a grant of
    /// that workspace (owner only); without, as the host.
    pub async fn revoke_grant(self, session: Option<&str>, grant: &str) -> Result<()> {
        let op = Op::RevokeGrant {
            grant: grant.to_owned(),
            session: session.map(str::to_owned),
        };
        self.0.done(op).await
    }

    /// Owner only: the service's effective settings and the source of each.
    pub async fn settings(self) -> Result<Vec<settings::Setting>> {
        match self.0.request(Op::Settings).await? {
            Reply::Settings { settings } => Ok(settings),
            other => Err(unexpected(other)),
        }
    }

    /// Owner only: the app registered as the visible browser; `None` when it
    /// is Clast Browser.
    pub async fn app(self) -> Result<Option<BrowserApp>> {
        match self.0.request(Op::GetBrowserApp).await? {
            Reply::BrowserApp { app } => Ok(app),
            other => Err(unexpected(other)),
        }
    }

    /// Owner only: registers `app` as the visible browser, or Clast Browser
    /// again with `None` ([`crate::host`], "Be the visible browser"). Only
    /// do this when the person chose it, for example with a button.
    pub async fn set_app(self, app: Option<BrowserApp>) -> Result<()> {
        self.0.done(Op::SetBrowserApp { app }).await
    }

    /// Owner only: every workspace.
    pub async fn list_sessions(self) -> Result<Vec<SessionInfo>> {
        match self.0.request(Op::ListSessions).await? {
            Reply::Sessions { sessions } => Ok(sessions),
            other => Err(unexpected(other)),
        }
    }

    /// Owner only: the requests for a workspace that wait in line
    /// ([`WorkspaceOptions::wait_for_room`](crate::WorkspaceOptions::wait_for_room)),
    /// the first one first, and why.
    pub async fn waiting_sessions(self) -> Result<Vec<WaitingSession>> {
        match self.0.request(Op::ListWaiting).await? {
            Reply::Waiting { waiting } => Ok(waiting),
            other => Err(unexpected(other)),
        }
    }

    /// Owner only: what the browser's processes and each session's tabs
    /// cost. Takes about a second, the CPU sample.
    pub async fn stats(self) -> Result<Stats> {
        match self.0.request(Op::Stats).await? {
            Reply::Stats(stats) => Ok(stats),
            other => Err(unexpected(other)),
        }
    }

    /// Owner only: history entries, newest first; with `text`, those whose
    /// URL or title contains it, ignoring case.
    pub async fn history(
        self,
        text: Option<&str>,
        limit: Option<usize>,
    ) -> Result<Vec<HistoryEntry>> {
        let text = text.map(str::to_owned);
        match self.0.request(Op::HistoryList { text, limit }).await? {
            Reply::History { entries } => Ok(entries),
            other => Err(unexpected(other)),
        }
    }

    /// Owner only: removes the history entries with these ids.
    pub async fn history_delete(self, ids: &[String]) -> Result<()> {
        let ids = ids.to_vec();
        match self.0.request(Op::HistoryDelete { ids }).await? {
            Reply::Done => Ok(()),
            other => Err(unexpected(other)),
        }
    }

    /// Owner only: removes every history entry, or those visited at or
    /// after `since` (Unix milliseconds).
    pub async fn history_clear(self, since: Option<u64>) -> Result<()> {
        match self.0.request(Op::HistoryClear { since }).await? {
            Reply::Done => Ok(()),
            other => Err(unexpected(other)),
        }
    }

    /// Host only: the local dev servers to show on a new tab.
    pub async fn list_dev_servers(self) -> Result<Vec<DevServerProject>> {
        match self.0.request(Op::ListDevServers).await? {
            Reply::DevServers { projects } => Ok(projects),
            other => Err(unexpected(other)),
        }
    }

    /// Owner only: puts the session in `ending`; ten seconds later its tabs
    /// close and its tokens and connections end, unless
    /// [`Browser::cancel_end`] comes first.
    pub async fn end_session(self, id: &str) -> Result<()> {
        self.0
            .done(Op::EndSession {
                id: id.to_owned(),
                delete_space: false,
            })
            .await
    }

    /// Owner only: [`Self::end_session`] for a project's own space
    /// ([`SessionInfo::space`]), which deletes its logins and tabs. Ask the
    /// person first.
    pub async fn delete_space(self, id: &str) -> Result<()> {
        self.0
            .done(Op::EndSession {
                id: id.to_owned(),
                delete_space: true,
            })
            .await
    }

    /// Owner only: restores a session that is `ending`.
    pub async fn cancel_end(self, id: &str) -> Result<()> {
        self.0.done(Op::CancelEnd { id: id.to_owned() }).await
    }

    /// Owner only: a `settled` session is active again; its tabs load
    /// their last URLs on their next use, still signed in.
    pub async fn revive_session(self, id: &str) -> Result<()> {
        self.0.done(Op::ReviveSession { id: id.to_owned() }).await
    }

    /// Host only: lets agents ask to join under `title`, or stops that
    /// with `None`, for as long as this connection lasts.
    pub async fn set_joinable(self, title: Option<&str>) -> Result<()> {
        let title = title.map(str::to_owned);
        self.0
            .done(Op::SetJoinable {
                title,
                profile: false,
            })
            .await
    }

    /// Host only: [`Self::set_joinable`] for a window on the person's
    /// profile. A join with no other scope lasts [`JoinScope::ThisTime`],
    /// and grants from before the window was on the profile end now.
    pub async fn set_profile_joinable(self, title: &str) -> Result<()> {
        let title = Some(title.to_owned());
        self.0
            .done(Op::SetJoinable {
                title,
                profile: true,
            })
            .await
    }

    /// Host only: the person focused the workspace's window.
    pub async fn focused(self) -> Result<()> {
        self.0.done(Op::Focused).await
    }

    /// Host only: approves or denies an
    /// [`Event::JoinRequested`](crate::Event::JoinRequested).
    pub async fn answer_join(self, request: u64, allow: bool) -> Result<()> {
        self.0
            .done(Op::AnswerJoin {
                request,
                allow,
                scope: None,
                own_space: None,
                role: JoinRole::Agent,
            })
            .await
    }

    /// Host only: approves an
    /// [`Event::JoinRequested`](crate::Event::JoinRequested) for `scope`.
    /// [`JoinScope::Project`] needs a request that reported a project.
    pub async fn allow_join(self, request: u64, scope: JoinScope) -> Result<()> {
        self.0
            .done(Op::AnswerJoin {
                request,
                allow: true,
                scope: Some(scope),
                own_space: None,
                role: JoinRole::Agent,
            })
            .await
    }

    /// Host only: approves an
    /// [`Event::JoinRequested`](crate::Event::JoinRequested),
    /// choosing where the agent works: its project's own space, or this window. With no
    /// `scope` the approval lasts as [`Self::answer_join`]'s does. A service
    /// too old to know spaces would let the agent into the window, so the
    /// request stays unanswered there: [`ErrorCode::Unsupported`].
    ///
    /// `role` must be the request's: the service refuses an approval that
    /// names another, so only a host that showed the person a feature as a
    /// feature can let it in. For a feature `own_space` must be false and
    /// `scope` this time or none (until revoked); the service refuses others.
    pub async fn allow_join_in(
        self,
        request: u64,
        scope: Option<JoinScope>,
        own_space: bool,
        role: JoinRole,
    ) -> Result<()> {
        if own_space {
            self.0.knows_own_spaces().await?;
        }
        self.0
            .done(Op::AnswerJoin {
                request,
                allow: true,
                scope,
                own_space: Some(own_space),
                role,
            })
            .await
    }

    /// One session's open tabs, in the order they were opened. Owner only.
    /// Does not start or wake its browser.
    pub async fn session_tabs(self, session: &str) -> Result<Vec<TabSummary>> {
        self.0
            .request_tabs(Op::ListSessionTabs {
                session: session.to_owned(),
            })
            .await
    }

    /// Takes control of the tab for a person: other clients' mutations of
    /// it answer [`ErrorCode::UnderHumanControl`] until [`Browser::hand_back`]
    /// or this connection closes. Reads still work for everyone.
    pub async fn take_over(self, tab: &Tab) -> Result<()> {
        self.0.done(Op::Takeover { tab: tab.0.clone() }).await
    }

    /// Gives control of the tab back to every client; refs issued before
    /// are stale.
    pub async fn hand_back(self, tab: &Tab) -> Result<()> {
        self.0.done(Op::HandBack { tab: tab.0.clone() }).await
    }

    /// The owner or the session's app grant sends `input` to `tab` of the headless
    /// session `session` (#10). The first input takes the tab over for this
    /// connection: an agent's call already running finishes first, and
    /// another driven tab is handed back. An app drive answers
    /// [`ErrorCode::Busy`] while another connection drives. Agents' changes of the tab answer
    /// [`ErrorCode::UnderHumanControl`] until [`Browser::drive_end`] or this
    /// connection closes, and a [`Watch`] of it streams at
    /// `view.drive_fps`. Points are viewport CSS pixels.
    /// A [`DriveInput::Copy`] answers with its text: use
    /// [`Browser::drive_copy`] for it. Popups open in the page; a client
    /// that shows them itself uses [`Browser::drive_popups`].
    pub async fn drive(self, session: &str, tab: &Tab, input: DriveInput) -> Result<()> {
        let op = Op::Drive {
            session: session.to_owned(),
            tab: tab.0.clone(),
            input,
            popups: false,
            press: Press::default(),
        };
        self.0.done(op).await
    }

    /// The owner or the session's app grant reads the dialog open in a
    /// watched tab, even before takeover.
    /// A service without support for this operation answers
    /// [`ErrorCode::Unsupported`] and closes the connection.
    pub async fn watched_dialog(self, session: &str, tab: &Tab) -> Result<WatchedDialogState> {
        self.request_watched_dialog(session, tab, None).await
    }

    /// Answers the identified dialog from the connection driving the tab
    /// and returns the dialog now open, if any. An answer to a closed or
    /// replaced dialog fails with [`ErrorCode::NoDialog`].
    pub async fn answer_watched_dialog(
        self,
        session: &str,
        tab: &Tab,
        dialog_id: u64,
        accept: bool,
        text: Option<String>,
    ) -> Result<WatchedDialogState> {
        self.request_watched_dialog(
            session,
            tab,
            Some(clast_browser_protocol::WatchedDialogAnswer {
                id: dialog_id,
                accept,
                text,
            }),
        )
        .await
    }

    async fn request_watched_dialog(
        self,
        session: &str,
        tab: &Tab,
        answer: Option<clast_browser_protocol::WatchedDialogAnswer>,
    ) -> Result<WatchedDialogState> {
        let reply = self
            .0
            .request(Op::WatchedDialog {
                session: session.to_owned(),
                tab: tab.0.clone(),
                answer,
            })
            .await;
        match reply {
            Ok(Reply::WatchedDialog {
                dialog,
                driving,
                right_click,
                middle_click,
                opening,
                loading,
            }) => Ok(WatchedDialogState {
                dialog,
                driving,
                right_click,
                middle_click,
                opening,
                loading: loading || opening,
            }),
            Ok(other) => Err(unexpected(other)),
            Err(Error::Rejected(body))
                if body.code == ErrorCode::BadRequest
                    && body.message.contains("unknown variant `watched_dialog`") =>
            {
                Err(Error::Service(ErrorBody {
                    code: ErrorCode::Unsupported,
                    message: "Update the browser service to show dialogs in the watched tab."
                        .into(),
                }))
            }
            Err(error) => Err(error),
        }
    }

    /// Owner only: [`Browser::drive`] for a client that shows the page's
    /// popups itself (#15). A press or release on a `<select>` or a color
    /// input answers with the [`Popup`] the page would have opened, which
    /// stays closed: show it, then send [`DriveInput::Choose`] or
    /// [`DriveInput::Color`] naming it. A date or time field keeps its
    /// picker closed and takes typed digits. A service older than this
    /// answers as [`Browser::drive`] does.
    pub async fn drive_popups(
        self,
        session: &str,
        tab: &Tab,
        input: DriveInput,
    ) -> Result<Option<Popup>> {
        self.drive_press(session, tab, input, Press::default())
            .await
    }

    /// Owner only: [`Browser::drive_popups`] for an input that `press` tells
    /// more about: the middle button, or keys held with it. A service older
    /// than this presses the left button plainly, so send the middle one only
    /// for a tab with [`WatchedDialogState::middle_click`].
    pub async fn drive_press(
        self,
        session: &str,
        tab: &Tab,
        input: DriveInput,
        press: Press,
    ) -> Result<Option<Popup>> {
        let op = Op::Drive {
            session: session.to_owned(),
            tab: tab.0.clone(),
            input,
            popups: true,
            press,
        };
        match self.0.request(op).await? {
            Reply::Done => Ok(None),
            Reply::Popup { popup } => Ok(Some(popup)),
            other => Err(unexpected(other)),
        }
    }

    /// Owner only: [`Browser::drive`] with [`DriveInput::Copy`] (#14): the
    /// page's selected text, for the person's clipboard, empty when nothing
    /// is selected. With `cut`, a selection in an editable field is
    /// deleted too.
    pub async fn drive_copy(self, session: &str, tab: &Tab, cut: bool) -> Result<String> {
        let op = Op::Drive {
            session: session.to_owned(),
            tab: tab.0.clone(),
            input: DriveInput::Copy { cut },
            popups: false,
            press: Press::default(),
        };
        match self.0.request(op).await? {
            Reply::Copied { text } => Ok(text),
            other => Err(unexpected(other)),
        }
    }

    /// Owner only: a hover ([`DriveInput::Move`] without `pressed`) of a tab
    /// the person drives (#15): the CSS cursor keyword under the pointer.
    pub async fn drive_hover(self, session: &str, tab: &Tab, at: [f64; 2]) -> Result<String> {
        let op = Op::Drive {
            session: session.to_owned(),
            tab: tab.0.clone(),
            input: DriveInput::Move {
                x: at[0],
                y: at[1],
                pressed: false,
            },
            popups: false,
            press: Press::default(),
        };
        match self.0.request(op).await? {
            Reply::Cursor { cursor } => Ok(cursor),
            other => Err(unexpected(other)),
        }
    }

    /// The owner or the session's app grant hands back a tab [`Browser::drive`] took; refs issued
    /// before are stale. A tab nobody holds is a no-op.
    pub async fn drive_end(self, session: &str, tab: &Tab) -> Result<()> {
        let op = Op::DriveEnd {
            session: session.to_owned(),
            tab: tab.0.clone(),
        };
        self.0.done(op).await
    }

    /// Pick once on a dedicated connection for the owner or the session's
    /// app grant. Dropping the connection cancels a pending pick. Input
    /// continues over the watch's driver.
    pub async fn pick_clip(self, session: &str, tab: &Tab) -> Result<(String, u64)> {
        match self
            .0
            .request(Op::WatchClip {
                session: session.into(),
                tab: tab.0.clone(),
                reference: None,
            })
            .await?
        {
            Reply::ClipTarget {
                reference,
                revision,
            } => Ok((reference, revision)),
            other => Err(unexpected(other)),
        }
    }

    /// One page-only frame in a watched session, for the owner or its app grant.
    pub async fn clip_frame(self, session: &str, tab: &Tab, reference: &str) -> Result<Screenshot> {
        match self
            .0
            .request(Op::WatchClip {
                session: session.into(),
                tab: tab.0.clone(),
                reference: Some(reference.into()),
            })
            .await?
        {
            Reply::Screenshot {
                png_base64,
                revision,
                element,
                note_capture,
            } => Screenshot::decode(png_base64, revision, element, note_capture),
            other => Err(unexpected(other)),
        }
    }
}
