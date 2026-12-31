//! Tell the person about agent requests and newly visible tabs as system
//! notifications, or as banners when notifications are unavailable.

use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use clast_browser_sdk::settings::{self, Key};
use clast_browser_sdk::{BrowserMode, SessionInfo, SessionState};

use crate::sessions::{self, Row};
use crate::status::reason;

/// An alert worded for a notification or a banner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Alert {
    pub session: String,
    /// When the session was made, or when the window got its own workspace, if
    /// the alert is about that. A service that starts anew gives the ids to
    /// other sessions, which only their time tells apart.
    pub created_ms: Option<u64>,
    /// The server's name; `None` for a session of this computer.
    pub server: Option<String>,
    pub about: About,
    pub text: String,
}

/// What each server in the list says: its sessions, or `None` while it does
/// not answer.
pub type Servers = Vec<(String, Option<Vec<SessionInfo>>)>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum About {
    /// An agent asks for the person in `tab`.
    Request { tab: String, request: String },
    /// An agent's first visible tab.
    VisibleTab(String),
    /// An agent asks to join, in the window or in its project's own space:
    /// Allow or Deny join request `id`.
    Join {
        id: u64,
        own_space: bool,
        project: Option<String>,
    },
    /// An agent's sign-in or login fill request waits for the person's
    /// approval in a window.
    Signin(u64),
}

impl Alert {
    pub fn id(&self) -> String {
        let session = match self.created_ms {
            Some(made) => format!("{}@{made}", self.session),
            None => self.session.clone(),
        };
        match &self.about {
            About::Request { request, .. } => match &self.server {
                Some(server) => format!("{SERVER}{server}/{session}/{request}"),
                None => format!("{session}/{request}"),
            },
            About::VisibleTab(tab) => format!("visible/{session}/{tab}"),
            About::Join { id, own_space, .. } => {
                let kind = if *own_space { "space" } else { "join" };
                format!("{kind}/{session}/{id}")
            }
            About::Signin(request) => format!("signin/{session}/{request}"),
        }
    }

    /// Nothing ends this alert but the person or a newer one.
    pub fn one_off(&self) -> bool {
        matches!(self.about, About::VisibleTab(_))
    }

    pub fn join(
        (session, created_ms): (String, Option<u64>),
        (id, own_space): (u64, bool),
        name: &str,
        project: Option<String>,
    ) -> Self {
        let wants = if own_space {
            "wants its own space in this browser"
        } else {
            "wants to use this browser"
        };
        Self {
            session,
            created_ms,
            server: None,
            about: About::Join {
                id,
                own_space,
                project,
            },
            text: format!("{name} {wants}"),
        }
    }

    /// Opening it shows the window's prompt, never the session, so its time
    /// does not matter.
    pub fn signin(session: String, request: u64, text: String) -> Self {
        Self {
            session,
            created_ms: None,
            server: None,
            about: About::Signin(request),
            text,
        }
    }

    pub fn visible_tab(
        (session, created_ms): (String, Option<u64>),
        tab: String,
        name: &str,
    ) -> Self {
        Self {
            session,
            created_ms,
            server: None,
            about: About::VisibleTab(tab),
            text: format!("{name} opened a visible tab"),
        }
    }
}

/// What the active Space allows the window to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowVisibility {
    /// In use by the person (key in the active app), in another Space,
    /// under a fullscreen app, or no native window.
    Unavailable,
    Visible,
    Hidden,
}

/// `view.agent_open`: what the person sees of an agent's first visible tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentOpen {
    /// The window, without taking focus, and a notification.
    ShowInactive,
    Notify,
    None,
}

impl AgentOpen {
    /// The setting as `settings.toml` in `state_dir` has it now; the default
    /// without a readable, valid file.
    pub fn read(state_dir: Option<&Path>) -> Self {
        let file = state_dir.and_then(|dir| settings::File::read(dir).ok());
        match file.as_ref().and_then(|file| file.get(Key::AgentOpen)) {
            Some("notify") => Self::Notify,
            Some("none") => Self::None,
            _ => Self::ShowInactive,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FirstTab {
    /// Only list it.
    Quiet,
    Notify,
    Select,
    ShowAndSelect,
}

/// What the app does about a new sign-in request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SigninPrompt {
    /// A window on screen shows the prompt.
    Nothing,
    /// Only a notification; opening it shows the prompt.
    Notify,
    /// The window without taking focus, and a notification.
    ShowAndNotify,
}

/// What a new sign-in request needs. It cannot proceed without the person,
/// so `view.agent_open` only decides whether the window opens by itself:
/// `window` is none when no window is open.
pub fn signin_prompt(setting: AgentOpen, window: Option<WindowVisibility>) -> SigninPrompt {
    match (setting, window) {
        (AgentOpen::ShowInactive, Some(WindowVisibility::Visible)) => SigninPrompt::Nothing,
        (AgentOpen::ShowInactive, None | Some(WindowVisibility::Hidden)) => {
            SigninPrompt::ShowAndNotify
        }
        _ => SigninPrompt::Notify,
    }
}

/// One first tab per approved grant in this window, even across the agent's
/// reconnects and after its first tab closes.
#[derive(Default)]
pub struct AgentTabs(HashSet<String>);

impl AgentTabs {
    pub fn opened(
        &mut self,
        grant: String,
        setting: AgentOpen,
        window: WindowVisibility,
    ) -> Option<FirstTab> {
        self.0.insert(grant).then_some(match (setting, window) {
            (AgentOpen::None, _) => FirstTab::Quiet,
            (AgentOpen::Notify, _) | (_, WindowVisibility::Unavailable) => FirstTab::Notify,
            (AgentOpen::ShowInactive, WindowVisibility::Visible) => FirstTab::Select,
            (AgentOpen::ShowInactive, WindowVisibility::Hidden) => FirstTab::ShowAndSelect,
        })
    }
}

/// Whether the system lets the shell post notifications.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Permission {
    /// Not asked yet: the first alert asks.
    Unasked,
    /// Asked; the person has not answered.
    Asking,
    Granted,
    /// Denied, or notifications cannot work here (a dev build has no
    /// bundle id); the reason is logged once.
    Unavailable(String),
}

/// What to do with alerts, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// Ask the system for permission to notify.
    Ask,
    Notify(Alert),
    /// Show it in the window: notifications are unavailable.
    Banner(Alert),
    /// The request ended: remove its notification or banner.
    Withdraw(String),
}

/// Which requests the person was already told about, and how to tell them.
#[derive(Debug)]
pub struct Alerts {
    permission: Permission,
    /// Every request alerted and still open, by [`Alert::id`], and the server
    /// it is on.
    told: BTreeMap<String, Option<String>>,
    /// Alerts held while the permission question is open.
    held: Vec<Alert>,
}

impl Default for Alerts {
    fn default() -> Self {
        Self::new(Permission::Unasked)
    }
}

impl Alerts {
    pub fn new(permission: Permission) -> Self {
        Self {
            permission,
            told: BTreeMap::new(),
            held: Vec::new(),
        }
    }

    pub fn permission(&self) -> &Permission {
        &self.permission
    }

    /// The steps for the service's current session list: each request not
    /// seen before gets one alert, however often it is listed; each one no
    /// longer listed is withdrawn.
    pub fn update(&mut self, sessions: &[SessionInfo]) -> Vec<Step> {
        self.update_on(None, open_requests(sessions))
    }

    /// The same for the servers in the list. One that does not answer ends
    /// nothing, so its requests are not told again once it does. What was
    /// asked on a server that left the list is withdrawn.
    pub fn update_servers(&mut self, servers: &Servers) -> Vec<Step> {
        let listed = |name: &String| servers.iter().any(|(server, _)| server == name);
        let mut left: Vec<_> = self.told.values().flatten().cloned().collect();
        left.retain(|name| !listed(name));
        left.dedup();
        let left = left.iter().map(|name| (name, Vec::new()));
        let answered = servers.iter().filter_map(|(name, sessions)| {
            let sessions = sessions.as_deref()?;
            Some((name, requests(Some(name), sessions).collect()))
        });
        let all: Vec<(_, Vec<_>)> = left.chain(answered).collect();
        all.into_iter()
            .flat_map(|(name, open)| self.update_on(Some(name), open))
            .collect()
    }

    /// `open` is all that is asked for on `server`, or on this computer.
    fn update_on(&mut self, server: Option<&str>, open: Vec<Alert>) -> Vec<Step> {
        let listed = |id: &str| open.iter().any(|alert| alert.id() == id);
        let mut steps = Vec::new();
        self.told.retain(|id, on| {
            let stays = on.as_deref() != server || listed(id);
            if !stays {
                steps.push(Step::Withdraw(id.clone()));
            }
            stays
        });
        self.held.retain(|held| {
            !matches!(held.about, About::Request { .. })
                || held.server.as_deref() != server
                || listed(&held.id())
        });
        for alert in open {
            let on = server.map(str::to_owned);
            if self.told.insert(alert.id(), on).is_none() {
                steps.extend(self.deliver(alert));
            }
        }
        steps
    }

    /// The [`Alert::id`] of each request that was told and has not ended.
    pub fn told(&self) -> impl Iterator<Item = &str> {
        self.told.keys().map(String::as_str)
    }

    /// What `id` was about ended: its alert goes, shown or still held.
    pub fn withdraw(&mut self, id: String) -> Step {
        self.held.retain(|held| held.id() != id);
        Step::Withdraw(id)
    }

    /// The system answered: alerts held for the answer go out now.
    pub fn set_permission(&mut self, permission: Permission) -> Vec<Step> {
        self.permission = permission;
        std::mem::take(&mut self.held)
            .into_iter()
            .flat_map(|alert| self.deliver(alert))
            .collect()
    }

    pub fn deliver(&mut self, alert: Alert) -> Vec<Step> {
        match &self.permission {
            Permission::Granted => vec![Step::Notify(alert)],
            Permission::Unavailable(_) => vec![Step::Banner(alert)],
            Permission::Asking => {
                self.held.push(alert);
                Vec::new()
            }
            Permission::Unasked => {
                self.permission = Permission::Asking;
                self.held.push(alert);
                vec![Step::Ask]
            }
        }
    }
}

/// Every open request for the person, in the order the sessions are listed.
pub fn open_requests(sessions: &[SessionInfo]) -> Vec<Alert> {
    requests(None, sessions).collect()
}

/// The same on the servers that answer.
pub fn server_requests(servers: &Servers) -> Vec<Alert> {
    let answering = |(name, sessions): &'_ (String, Option<Vec<SessionInfo>>)| {
        let sessions = sessions.as_deref().unwrap_or_default();
        requests(Some(name), sessions).collect::<Vec<_>>()
    };
    servers.iter().flat_map(answering).collect()
}

/// What is asked for in `sessions`, which are on `server` or here.
pub fn requests<'a>(
    server: Option<&'a str>,
    sessions: &'a [SessionInfo],
) -> impl Iterator<Item = Alert> + 'a {
    sessions.iter().flat_map(move |session| {
        let mut name = name(&sessions::row(session, 0));
        if let Some(server) = server {
            name = format!("{name} on {server}");
        }
        session.human_requests.iter().map(move |request| Alert {
            session: session.id.clone(),
            created_ms: Some(session.created_ms),
            server: server.map(str::to_owned),
            about: About::Request {
                tab: request.tab.clone(),
                request: request.request.clone(),
            },
            text: format!("{name} needs you: {}", reason(request.reason)),
        })
    })
}

fn name(row: &Row) -> String {
    if row.glyph.is_empty() {
        row.label.clone()
    } else {
        format!("{} {}", row.glyph, row.label)
    }
}

/// What an opened alert points at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Tab(String),
    /// A request id, whose tab the session list names. A notification
    /// clicked after the app restarted knows only that.
    Request(String),
    /// A join request, which the window's own prompt shows.
    Join {
        id: u64,
        own_space: bool,
    },
    /// A sign-in request, which the window's own prompt shows.
    Signin,
}

/// Begins the [`Alert::id`] of a request on a server.
const SERVER: &str = "server/";

/// The server that the request with this [`Alert::id`] is on, if it is on one.
/// Only the list of servers knows where that is.
pub fn server_of(id: &str) -> Option<&str> {
    // The name can be a path.
    id.strip_prefix(SERVER)?.rsplitn(3, '/').nth(2)
}

/// The session a notification names, and its time ([`Alert::created_ms`]). One
/// from before the app wrote the time has none.
pub type Named<'a> = (&'a str, Option<u64>);

/// Convert a notification's identifier to the session and tab or request
/// it names on this computer. Keep existing request identifiers readable.
pub fn notification_target(id: &str) -> Option<(Named<'_>, Target)> {
    let (session, target) = if let Some(visible) = id.strip_prefix("visible/") {
        let (session, tab) = visible.rsplit_once('/')?;
        (session, Target::Tab(tab.to_owned()))
    } else if let Some(join) = id.strip_prefix("join/") {
        join_target(join, false)?
    } else if let Some(signin) = id.strip_prefix("signin/") {
        (signin.rsplit_once('/')?.0, Target::Signin)
    } else if let Some(space) = id.strip_prefix("space/") {
        join_target(space, true)?
    } else {
        let (session, request) = id.rsplit_once('/')?;
        (session, Target::Request(request.to_owned()))
    };
    let named = match session.rsplit_once('@') {
        Some((session, made)) => (session, Some(made.parse().ok()?)),
        None => (session, None),
    };
    Some((named, target))
}

fn join_target(join: &str, own_space: bool) -> Option<(&str, Target)> {
    let (session, id) = join.rsplit_once('/')?;
    let id = id.parse().ok()?;
    Some((session, Target::Join { id, own_space }))
}

/// The tab `target` names in `session`; none when its request ended.
pub fn tab_of(sessions: &[SessionInfo], session: &str, target: &Target) -> Option<String> {
    match target {
        Target::Tab(tab) => Some(tab.clone()),
        Target::Join { .. } | Target::Signin => None,
        Target::Request(request) => sessions
            .iter()
            .find(|s| s.id == session)?
            .human_requests
            .iter()
            .find(|r| r.request == *request)
            .map(|r| r.tab.clone()),
    }
}

/// What opening an alert shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reveal {
    /// Watch the headless tab live, under this banner (#9).
    Watch(String),
    /// Select the tab in the window's own tab list.
    Select,
    /// The tab is gone: open the session's row in the sessions section.
    Row,
}

/// The window's workspace id, and whether its tab list has a tab.
pub type Own<'a> = (&'a str, &'a dyn Fn(&str) -> bool);

/// Where opening the alert for `tab` of `session` takes the person.
/// `own` is the window's workspace id and whether its tab list has a tab:
/// tab ids repeat across workspaces, so only the window's own session
/// selects one.
pub fn reveal(sessions: &[SessionInfo], session: &str, tab: &str, own: Option<Own<'_>>) -> Reveal {
    if let Some((workspace, own_tab)) = own
        && workspace == session
    {
        return if own_tab(tab) {
            Reveal::Select
        } else {
            Reveal::Row
        };
    }
    let Some(info) = sessions.iter().find(|s| s.id == session) else {
        return Reveal::Row;
    };
    if info.mode == Some(BrowserMode::Headless)
        && info.state != SessionState::Settled
        && info.open_tabs.iter().any(|t| t == tab)
    {
        Reveal::Watch(sessions::watch_banner(&sessions::row(info, 0)))
    } else {
        Reveal::Row
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(id: &str, mode: &str, requests: &[(&str, &str)]) -> SessionInfo {
        let requests: Vec<_> = requests
            .iter()
            .map(|(tab, request)| {
                serde_json::json!({"tab": tab, "request": request, "reason": "login", "since_ms": 0})
            })
            .collect();
        serde_json::from_value(serde_json::json!({
            "id": id,
            "created_ms": 0,
            "agents": 1,
            "tabs": 1,
            "provenance": "explicit",
            "state": "active",
            "identity": {"color": 0, "glyph": "Ab", "silhouette": 0, "avatar_seed": "00", "recipe": 1},
            "human_requests": requests,
            "mode": mode,
            "engine": "chromium",
            "open_tabs": ["t1"],
        }))
        .unwrap()
    }

    fn notified(steps: &[Step]) -> Vec<String> {
        steps
            .iter()
            .filter_map(|step| match step {
                Step::Notify(alert) => Some(alert.id()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn one_notification_per_request_however_often_it_is_listed() {
        let mut alerts = Alerts::new(Permission::Granted);
        let listed = [session("w1", "headless", &[("t1", "h1")])];
        let steps = alerts.update(&listed);
        assert_eq!(
            steps,
            [Step::Notify(Alert {
                session: "w1".into(),
                created_ms: Some(0),
                server: None,
                about: About::Request {
                    tab: "t1".into(),
                    request: "h1".into(),
                },
                text: "Ab w1 needs you: sign in".into(),
            })]
        );
        assert_eq!(alerts.update(&listed), []);
        assert_eq!(alerts.update(&listed), []);
        let second = [session("w1", "headless", &[("t1", "h1"), ("t2", "h2")])];
        assert_eq!(notified(&alerts.update(&second)), ["w1@0/h2"]);
    }

    #[test]
    fn servers_with_the_same_ids_alert_each_and_only_once() {
        let mut alerts = Alerts::new(Permission::Granted);
        let asks = || Some(vec![session("w1", "headless", &[("t1", "h1")])]);
        let servers = |one, two| vec![("me@one".to_owned(), one), ("/two/x".to_owned(), two)];
        assert_eq!(alerts.update_servers(&servers(None, None)), []);
        alerts.update(&asks().unwrap());
        let steps = alerts.update_servers(&servers(asks(), None));
        let one = "server/me@one/w1@0/h1";
        assert_eq!(notified(&steps), [one]);
        assert!(
            matches!(&steps[..], [Step::Notify(a)] if a.text == "Ab w1 on me@one needs you: sign in")
        );
        let steps = alerts.update_servers(&servers(None, asks()));
        let two = "server//two/x/w1@0/h1";
        assert_eq!(notified(&steps), [two]);
        assert_eq!(alerts.update_servers(&servers(asks(), None)), []);
        assert_eq!([one, two].map(server_of), [Some("me@one"), Some("/two/x")]);
        assert_eq!(server_of("w1@0/h1"), None);

        // What ends on one, or here, ends nothing on another.
        assert_eq!(alerts.update(&[]), [Step::Withdraw("w1@0/h1".into())]);
        let steps = alerts.update_servers(&servers(Some(Vec::new()), asks()));
        assert_eq!(steps, [Step::Withdraw(one.into())]);
        // A server that started anew gives the ids to other sessions.
        let mut anew = asks().unwrap();
        anew[0].created_ms = 7;
        let steps = alerts.update_servers(&servers(None, Some(anew)));
        assert_eq!(steps[0], Step::Withdraw(two.into()));
        assert_eq!(notified(&steps), ["server//two/x/w1@7/h1"]);
        assert_eq!(
            alerts.update_servers(&Vec::new()),
            [Step::Withdraw("server//two/x/w1@7/h1".into())],
            "it left the list"
        );
        assert_eq!(alerts.told().count(), 0);
    }

    #[test]
    fn the_same_request_id_in_two_sessions_is_two_requests() {
        let mut alerts = Alerts::new(Permission::Granted);
        let listed = [
            session("w1", "headless", &[("t1", "h1")]),
            session("w2", "headless", &[("t1", "h1")]),
        ];
        assert_eq!(notified(&alerts.update(&listed)), ["w1@0/h1", "w2@0/h1"]);
    }

    #[test]
    fn an_ended_request_is_withdrawn_once() {
        let mut alerts = Alerts::new(Permission::Granted);
        alerts.update(&[session("w1", "headless", &[("t1", "h1")])]);
        let none = [session("w1", "headless", &[])];
        assert_eq!(alerts.update(&none), [Step::Withdraw("w1@0/h1".into())]);
        assert_eq!(alerts.update(&none), []);
    }

    #[test]
    fn a_session_that_got_the_id_after_a_restart_alerts_anew() {
        let mut alerts = Alerts::new(Permission::Granted);
        let mut listed = [session("w1", "headless", &[("t1", "h1")])];
        alerts.update(&listed);
        listed[0].created_ms = 7;
        let steps = alerts.update(&listed);
        assert_eq!(steps[0], Step::Withdraw("w1@0/h1".into()));
        assert_eq!(notified(&steps), ["w1@7/h1"]);
    }

    #[test]
    fn the_first_alert_asks_and_waits_for_the_answer() {
        let mut alerts = Alerts::default();
        let listed = [session("w1", "headless", &[("t1", "h1")])];
        assert_eq!(alerts.update(&listed), [Step::Ask]);
        // The agent takes another name meanwhile.
        let mut renamed = listed.clone();
        renamed[0].identity = None;
        assert_eq!(alerts.update(&renamed), []);
        assert_eq!(
            notified(&alerts.set_permission(Permission::Granted)),
            ["w1@0/h1"]
        );
        assert_eq!(alerts.update(&listed), []);
    }

    #[test]
    fn denied_permission_falls_back_to_the_banner() {
        let mut alerts = Alerts::default();
        let listed = [session("w1", "headless", &[("t1", "h1")])];
        assert_eq!(alerts.update(&listed), [Step::Ask]);
        let steps = alerts.set_permission(Permission::Unavailable("denied".into()));
        assert!(matches!(&steps[..], [Step::Banner(alert)] if alert.id() == "w1@0/h1"));
        let more = [session("w1", "headless", &[("t1", "h1"), ("t2", "h2")])];
        assert!(
            matches!(&alerts.update(&more)[..], [Step::Banner(alert)] if alert.id() == "w1@0/h2")
        );
    }

    #[test]
    fn a_request_that_ends_before_the_answer_is_never_shown() {
        let mut alerts = Alerts::default();
        alerts.update(&[session("w1", "headless", &[("t1", "h1")])]);
        alerts.update(&[session("w1", "headless", &[])]);
        assert_eq!(alerts.set_permission(Permission::Granted), []);
    }

    #[test]
    fn each_grant_gets_one_first_tab_decision() {
        let mut tabs = AgentTabs::default();
        for (grant, visibility, expected) in [
            ("g1", WindowVisibility::Hidden, FirstTab::ShowAndSelect),
            ("g2", WindowVisibility::Visible, FirstTab::Select),
            ("g3", WindowVisibility::Unavailable, FirstTab::Notify),
        ] {
            let show = AgentOpen::ShowInactive;
            assert_eq!(tabs.opened(grant.into(), show, visibility), Some(expected));
            assert_eq!(
                tabs.opened(grant.into(), show, WindowVisibility::Hidden),
                None
            );
        }
    }

    #[test]
    fn agent_open_decides_what_the_first_tab_shows() {
        use WindowVisibility::{Hidden, Unavailable, Visible};
        let dir = tempfile::tempdir().unwrap();
        let first = |window| {
            let setting = AgentOpen::read(Some(dir.path()));
            AgentTabs::default().opened("g".into(), setting, window)
        };
        assert_eq!(first(Hidden), Some(FirstTab::ShowAndSelect), "the default");
        for (value, expected) in [("notify", FirstTab::Notify), ("none", FirstTab::Quiet)] {
            settings::set(dir.path(), "view.agent_open", value).unwrap();
            for window in [Hidden, Visible, Unavailable] {
                assert_eq!(first(window), Some(expected), "{value} {window:?}");
            }
        }
        settings::set(dir.path(), "view.agent_open", "show_inactive").unwrap();
        assert_eq!(first(Visible), Some(FirstTab::Select));
        assert_eq!(AgentOpen::read(None), AgentOpen::ShowInactive);
    }

    #[test]
    fn a_signin_always_tells_the_person() {
        use SigninPrompt::{Nothing, Notify, ShowAndNotify};
        use WindowVisibility::{Hidden, Unavailable, Visible};
        let show = AgentOpen::ShowInactive;
        assert_eq!(signin_prompt(show, None), ShowAndNotify, "the default");
        assert_eq!(signin_prompt(show, Some(Hidden)), ShowAndNotify);
        assert_eq!(signin_prompt(show, Some(Visible)), Nothing);
        assert_eq!(signin_prompt(show, Some(Unavailable)), Notify);
        for setting in [AgentOpen::Notify, AgentOpen::None] {
            for window in [None, Some(Hidden), Some(Visible), Some(Unavailable)] {
                assert_eq!(
                    signin_prompt(setting, window),
                    Notify,
                    "{setting:?} {window:?}"
                );
            }
        }
        let alert = Alert::signin("w1".into(), 7, "An agent wants to sign in".into());
        assert_eq!(alert.id(), "signin/w1/7");
        assert_eq!(
            notification_target(&alert.id()),
            Some((("w1", None), Target::Signin))
        );
    }

    #[test]
    fn a_join_that_ends_before_the_permission_answer_is_never_shown() {
        let mut alerts = Alerts::default();
        let join = |id| Alert::join(("w1".into(), Some(5)), (id, false), "Example agent", None);
        assert_eq!(alerts.deliver(join(1)), [Step::Ask]);
        assert_eq!(alerts.deliver(join(2)), []);
        assert_eq!(alerts.update(&[]), [], "no session lists a join");
        assert_eq!(
            alerts.withdraw(join(1).id()),
            Step::Withdraw("join/w1@5/1".into())
        );
        assert_eq!(
            alerts.set_permission(Permission::Granted),
            [Step::Notify(join(2))]
        );
        let space = Alert::join(("w1".into(), Some(5)), (2, true), "Example agent", None);
        assert_eq!(
            space.text,
            "Example agent wants its own space in this browser"
        );
        for (alert, own_space) in [(join(2), false), (space, true)] {
            let target = Target::Join { id: 2, own_space };
            assert_eq!(
                notification_target(&alert.id()),
                Some((("w1", Some(5)), target))
            );
        }
    }

    #[test]
    fn visible_tab_alert_survives_request_polling_and_targets_the_tab() {
        let mut alerts = Alerts::default();
        let alert = Alert::visible_tab(("w1".into(), Some(5)), "t1".into(), "Example agent");
        assert_eq!(alert.text, "Example agent opened a visible tab");
        assert_eq!(alerts.deliver(alert.clone()), [Step::Ask]);
        assert!(alerts.update(&[]).is_empty());
        assert_eq!(
            alerts.set_permission(Permission::Granted),
            [Step::Notify(alert.clone())]
        );
        assert_eq!(
            notification_target(&alert.id()),
            Some((("w1", Some(5)), Target::Tab("t1".into())))
        );
        let request = |made| Some((("w1", made), Target::Request("h1".into())));
        assert_eq!(notification_target("w1@5/h1"), request(Some(5)));
        assert_eq!(notification_target("w1/h1"), request(None), "an older app");
        let mut dev = Alerts::new(Permission::Unavailable("no bundle id".into()));
        assert_eq!(dev.deliver(alert.clone()), [Step::Banner(alert)]);
    }

    #[test]
    fn reveal_watches_a_headless_tab_and_selects_the_windows_own() {
        let has_t1: &dyn Fn(&str) -> bool = &|t| t == "t1";
        let headless = [session("w1", "headless", &[])];
        assert_eq!(
            reveal(&headless, "w1", "t1", Some(("w0", has_t1))),
            Reveal::Watch("Watching w1 · Chromium".into())
        );
        let visible = [session("w0", "visible", &[])];
        assert_eq!(
            reveal(&visible, "w0", "t1", Some(("w0", has_t1))),
            Reveal::Select
        );
    }

    #[test]
    fn reveal_never_selects_another_workspaces_tab_of_the_same_id() {
        let has_t1: &dyn Fn(&str) -> bool = &|t| t == "t1";
        let listed = [session("w0", "visible", &[]), session("w2", "visible", &[])];
        assert_eq!(
            reveal(&listed, "w2", "t1", Some(("w0", has_t1))),
            Reveal::Row
        );
        assert_eq!(reveal(&listed, "w0", "t1", None), Reveal::Row);
    }

    #[test]
    fn a_request_id_finds_its_tab_while_the_request_is_open() {
        let listed = [session("w1", "headless", &[("t2", "h3")])];
        let request = |r: &str| Target::Request(r.into());
        assert_eq!(tab_of(&listed, "w1", &request("h3")), Some("t2".into()));
        assert_eq!(tab_of(&listed, "w1", &request("h1")), None);
        assert_eq!(tab_of(&listed, "w9", &request("h3")), None);
        let tab = Target::Tab("t1".into());
        assert_eq!(tab_of(&listed, "w1", &tab), Some("t1".into()));
    }

    #[test]
    fn reveal_opens_the_row_when_the_tab_is_gone() {
        let any: &dyn Fn(&str) -> bool = &|_| true;
        let none: &dyn Fn(&str) -> bool = &|_| false;
        let listed = [session("w1", "headless", &[])];
        assert_eq!(reveal(&listed, "w1", "t9", Some(("w0", any))), Reveal::Row);
        assert_eq!(reveal(&listed, "w2", "t1", Some(("w0", any))), Reveal::Row);
        assert_eq!(reveal(&listed, "w0", "t1", Some(("w0", none))), Reveal::Row);
    }
}
