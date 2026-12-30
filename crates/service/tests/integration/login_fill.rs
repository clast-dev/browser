//! A saved-login fill: an agent joined to a profile window asks the host to
//! fill a saved login into a password field, and the password never reaches
//! the service. The SDK against a running service whose fake engine holds
//! the saved logins and the page's field.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use clast_browser_engine_fake::{FakeLogins, LoginEngine};
use clast_browser_sdk::{
    Client, ErrorCode, Event, JoinEnd, JoinScope, LoginField, LoginFill, ProfileHost, SigninKind,
    SigninScope, Subscription, Tab, WorkspaceGrant,
};
use clast_browser_service::Service;
use tokio::task::JoinHandle;
use tokio::time::timeout;

const ORIGIN: &str = "https://example.test";
const PAGE: &str = "https://example.test/login";
const ADA: &str = "ada-password-4f2a";
const GRACE: &str = "grace-password-91bc";

struct Env {
    socket: PathBuf,
    owner: String,
    service: Arc<Service>,
    logins: FakeLogins,
    dir: tempfile::TempDir,
}

async fn start() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("browser.sock");
    let listener = clast_browser_os::local::Listener::bind(&socket).unwrap();
    let logins = FakeLogins::default();
    logins.save(ORIGIN, "example.test", "ada", ADA);
    let (service, owner) = Service::new(LoginEngine(logins.clone()), dir.path().join("files"));
    // The person answers the join prompt here.
    service.set_auto_allow_join(false);
    tokio::spawn(service.clone().serve(listener));
    Env {
        socket,
        owner,
        service,
        logins,
        dir,
    }
}

/// A window on the person's profile, as the app shows it: the host
/// connection made it joinable, a subscription sees join requests, and the
/// profile host takes login fill requests.
struct Window {
    grant: WorkspaceGrant,
    host: Client,
    requests: Subscription,
    profile: ProfileHost,
}

/// An agent joined to a window, with its page's password field.
struct Agent {
    client: Client,
    token: String,
    grant: String,
    tab: Tab,
    field: String,
}

impl Env {
    async fn client(&self, token: &str) -> Client {
        Client::connect(&self.socket, token).await.unwrap()
    }

    async fn window(&self) -> Window {
        let grant = self
            .client(&self.owner)
            .await
            .create_workspace()
            .await
            .unwrap();
        let requests = self
            .client(&grant.host_token)
            .await
            .subscribe()
            .await
            .unwrap();
        let mut host = self.client(&grant.host_token).await;
        host.browser()
            .set_profile_joinable("Clast Browser")
            .await
            .unwrap();
        let profile = ProfileHost::attach(self.client(&self.owner).await)
            .await
            .unwrap();
        Window {
            grant,
            host,
            requests,
            profile,
        }
    }

    async fn approvals(&self) -> Vec<clast_browser_sdk::SigninEntry> {
        let mut owner = self.client(&self.owner).await;
        owner.signin().list_site_signins().await.unwrap()
    }
}

impl Window {
    /// An agent named `name` joins, reporting `project`, approved for `scope`.
    async fn join(
        &mut self,
        env: &Env,
        name: &str,
        project: Option<&str>,
        scope: JoinScope,
    ) -> Agent {
        let socket = env.socket.clone();
        let workspace = self.grant.workspace.clone();
        let (name, project) = (name.to_owned(), project.map(str::to_owned));
        let joining = tokio::spawn(async move {
            let mut pairing = Client::pair(&socket).await.unwrap();
            pairing
                .request_join_from(&workspace, &name, project.as_deref())
                .await
                .unwrap()
        });
        let request = loop {
            if let Event::JoinRequested { request, .. } = next(&mut self.requests).await {
                break request;
            }
        };
        self.host
            .browser()
            .allow_join(request, scope)
            .await
            .unwrap();
        let joined = joining.await.unwrap();
        let mut client = env.client(&joined.token).await;
        let tab = client.open_tab(Some(PAGE)).await.unwrap();
        let field = field_ref(&mut client, &tab).await;
        Agent {
            client,
            token: joined.token,
            grant: joined.grant,
            tab,
            field,
        }
    }

    async fn agent(&mut self, env: &Env) -> Agent {
        self.join(env, "Claude Code", None, JoinScope::ThisTime)
            .await
    }
}

/// The ref the page's password field has in its latest snapshot.
async fn field_ref(client: &mut Client, tab: &Tab) -> String {
    let snapshot = client.snapshot(tab).await.unwrap();
    let text = snapshot.content.text;
    let start = text.find("[ref=").expect("a ref") + "[ref=".len();
    text[start..].split(']').next().unwrap().to_owned()
}

type Filled = JoinHandle<(Client, clast_browser_sdk::Result<LoginFill>)>;

/// Starts the agent's fill in the background; the client comes back with
/// its answer.
fn fill(mut client: Client, tab: &Tab, field: &str) -> Filled {
    let (tab, field) = (tab.clone(), field.to_owned());
    tokio::spawn(async move {
        let filled = client.signin().fill_login(&tab, &field).await;
        (client, filled)
    })
}

async fn done(filling: Filled) -> (Client, clast_browser_sdk::Result<LoginFill>) {
    timeout(Duration::from_secs(5), filling)
        .await
        .expect("an answer in time")
        .unwrap()
}

async fn next<T: Next>(events: &mut T) -> Event {
    timeout(Duration::from_secs(5), events.next_event())
        .await
        .expect("an event in time")
        .unwrap()
        .expect("the connection stays open")
}

trait Next {
    async fn next_event(&mut self) -> clast_browser_sdk::Result<Option<Event>>;
}

impl Next for ProfileHost {
    async fn next_event(&mut self) -> clast_browser_sdk::Result<Option<Event>> {
        self.next().await
    }
}

impl Next for Subscription {
    async fn next_event(&mut self) -> clast_browser_sdk::Result<Option<Event>> {
        self.next().await
    }
}

/// A login fill request, as the profile host hears of it.
#[derive(Debug)]
struct Asked {
    request: u64,
    workspace: String,
    grant: String,
    name: String,
    site: String,
    project: Option<String>,
    approved: Option<SigninScope>,
    usernames: Vec<String>,
    field: LoginField,
}

async fn asked(profile: &mut ProfileHost) -> Asked {
    match next(profile).await {
        Event::LoginFillRequested {
            request,
            workspace,
            grant,
            name,
            site,
            project,
            approved,
            usernames,
            field,
        } => Asked {
            request,
            workspace,
            grant,
            name,
            site,
            project,
            approved,
            usernames,
            field,
        },
        other => panic!("expected a login fill request, got {other:?}"),
    }
}

async fn ended(profile: &mut ProfileHost) -> JoinEnd {
    match next(profile).await {
        Event::LoginFillEnded { reason, .. } => reason,
        other => panic!("expected the request's end, got {other:?}"),
    }
}

/// Whether the profile host hears of nothing for a moment.
async fn quiet(profile: &mut ProfileHost) -> bool {
    timeout(Duration::from_millis(300), profile.next())
        .await
        .is_err()
}

fn code<T>(result: clast_browser_sdk::Result<T>) -> Option<ErrorCode> {
    result.err().and_then(|e| e.code())
}

/// Fills once: the person allows it for `scope` (the one login, or the
/// named `username`).
async fn allowed(
    window: &mut Window,
    agent: Agent,
    scope: SigninScope,
    username: Option<&str>,
) -> (Agent, LoginFill) {
    let Agent {
        client,
        token,
        grant,
        tab,
        field,
    } = agent;
    let filling = fill(client, &tab, &field);
    let ask = asked(&mut window.profile).await;
    window
        .profile
        .allow_login_fill(ask.request, scope, username)
        .await
        .unwrap();
    assert_eq!(ended(&mut window.profile).await, JoinEnd::Allowed);
    let (client, filled) = done(filling).await;
    let agent = Agent {
        client,
        token,
        grant,
        tab,
        field,
    };
    (agent, filled.unwrap())
}

#[tokio::test]
async fn a_first_fill_asks_and_a_this_time_approval_covers_the_next() {
    let env = start().await;
    let mut window = env.window().await;
    let agent = window.agent(&env).await;

    let filling = fill(agent.client, &agent.tab, &agent.field);
    let ask = asked(&mut window.profile).await;
    assert_eq!(ask.workspace, window.grant.workspace);
    assert_eq!(ask.grant, agent.grant);
    assert_eq!(ask.name, "Claude Code");
    assert_eq!(ask.site, "example.test");
    assert_eq!((ask.project, ask.approved), (None, None));
    assert_eq!(ask.usernames, ["ada"]);
    window
        .profile
        .allow_login_fill(ask.request, SigninScope::ThisTime, None)
        .await
        .unwrap();
    assert_eq!(ended(&mut window.profile).await, JoinEnd::Allowed);
    let (mut client, filled) = done(filling).await;
    let filled = filled.unwrap();
    assert_eq!(
        (&*filled.site, &*filled.username, &*filled.value),
        ("example.test", "ada", "[secret]")
    );
    assert_eq!(env.logins.filled(), [("ada".into(), ADA.into())]);

    // The approval covers the next fill of this grant and site.
    let again = client
        .signin()
        .fill_login(&agent.tab, &agent.field)
        .await
        .unwrap();
    assert_eq!(again.username, "ada");
    assert!(quiet(&mut window.profile).await);
    assert_eq!(env.logins.filled().len(), 2);

    let approvals = env.approvals().await;
    assert_eq!(approvals.len(), 1);
    assert_eq!(approvals[0].kind, SigninKind::LoginFill);
    assert_eq!(approvals[0].grant.as_deref(), Some(&*agent.grant));
    assert_eq!(approvals[0].workspace, window.grant.workspace);
    assert_eq!(approvals[0].scope, SigninScope::ThisTime);
    assert_eq!(approvals[0].site.as_deref(), Some("example.test"));
}

#[tokio::test]
async fn a_site_approval_covers_its_grant_only_and_a_project_approval_its_project() {
    let env = start().await;
    let mut window = env.window().await;
    let first = window.agent(&env).await;
    let (first, _) = allowed(&mut window, first, SigninScope::Site, None).await;

    // Another grant of the same window asks again.
    let second = window.join(&env, "Second", None, JoinScope::ThisTime).await;
    let filling = fill(second.client, &second.tab, &second.field);
    let ask = asked(&mut window.profile).await;
    assert_eq!((ask.name.as_str(), ask.approved), ("Second", None));
    window.profile.deny_login_fill(ask.request).await.unwrap();
    assert_eq!(ended(&mut window.profile).await, JoinEnd::Denied);
    assert_eq!(code(done(filling).await.1), Some(ErrorCode::SigninDenied));

    // The first grant keeps its approval.
    let mut client = first.client;
    client
        .signin()
        .fill_login(&first.tab, &first.field)
        .await
        .unwrap();
    assert!(quiet(&mut window.profile).await);

    // A project's approval covers every grant reporting that project, and
    // no other project.
    let one = window
        .join(&env, "One", Some("/work/app"), JoinScope::ThisTime)
        .await;
    let (one, _) = allowed(&mut window, one, SigninScope::Project, None).await;
    let two = window
        .join(&env, "Two", Some("/work/app"), JoinScope::ThisTime)
        .await;
    let mut two_client = two.client;
    two_client
        .signin()
        .fill_login(&two.tab, &two.field)
        .await
        .unwrap();
    assert!(quiet(&mut window.profile).await);
    let elsewhere = window
        .join(&env, "Other", Some("/work/other"), JoinScope::ThisTime)
        .await;
    let filling = fill(elsewhere.client, &elsewhere.tab, &elsewhere.field);
    let ask = asked(&mut window.profile).await;
    assert_eq!(ask.project.as_deref(), Some("/work/other"));
    assert_eq!(ask.approved, None);
    window.profile.deny_login_fill(ask.request).await.unwrap();
    ended(&mut window.profile).await;
    done(filling).await.1.unwrap_err();

    // A project cannot be approved for a request that reported none.
    let plain = window.agent(&env).await;
    let filling = fill(plain.client, &plain.tab, &plain.field);
    let ask = asked(&mut window.profile).await;
    let refused = window
        .profile
        .allow_login_fill(ask.request, SigninScope::Project, None)
        .await;
    assert_eq!(code(refused), Some(ErrorCode::BadRequest));
    window
        .profile
        .allow_login_fill(ask.request, SigninScope::ThisTime, None)
        .await
        .unwrap();
    ended(&mut window.profile).await;
    done(filling).await.1.unwrap();
    drop(one);
}

#[tokio::test]
async fn several_saved_logins_ask_once_and_then_the_site_approval_remembers_the_pick() {
    let env = start().await;
    env.logins.save(ORIGIN, "example.test", "grace", GRACE);
    let mut window = env.window().await;
    let agent = window.agent(&env).await;

    let filling = fill(agent.client, &agent.tab, &agent.field);
    let ask = asked(&mut window.profile).await;
    assert_eq!(ask.usernames, ["ada", "grace"]);
    // A username is needed, and it is one of the listed ones.
    let missing = window
        .profile
        .allow_login_fill(ask.request, SigninScope::Site, None)
        .await;
    assert_eq!(code(missing), Some(ErrorCode::BadRequest));
    let unlisted = window
        .profile
        .allow_login_fill(ask.request, SigninScope::Site, Some("mallory"))
        .await;
    assert_eq!(code(unlisted), Some(ErrorCode::BadRequest));
    assert!(env.logins.filled().is_empty());
    window
        .profile
        .allow_login_fill(ask.request, SigninScope::Site, Some("grace"))
        .await
        .unwrap();
    ended(&mut window.profile).await;
    let (mut client, filled) = done(filling).await;
    assert_eq!(filled.unwrap().username, "grace");
    assert_eq!(env.logins.filled(), [("grace".into(), GRACE.into())]);

    // The site approval remembers the pick: no prompt, the same login.
    let again = client
        .signin()
        .fill_login(&agent.tab, &agent.field)
        .await
        .unwrap();
    assert_eq!(again.username, "grace");
    assert!(quiet(&mut window.profile).await);
    assert_eq!(env.logins.filled()[1], ("grace".into(), GRACE.into()));
    drop(client);
}

/// The page's field is a username field until the test says otherwise.
async fn to_password_page(env: &Env, agent: &mut Agent, path: &str) {
    env.logins.set_username_field(false);
    let url = format!("{ORIGIN}/{path}");
    agent.client.navigate(&agent.tab, &url).await.unwrap();
    agent.field = field_ref(&mut agent.client, &agent.tab).await;
}

#[tokio::test]
async fn an_identifier_first_sign_in_fills_the_same_login_on_both_steps_and_asks_once() {
    let env = start().await;
    env.logins.save(ORIGIN, "example.test", "grace", GRACE);
    env.logins.set_username_field(true);
    let mut window = env.window().await;
    let mut agent = window.agent(&env).await;

    // Step 1: the person picks grace for the username field.
    let filling = fill(agent.client, &agent.tab, &agent.field);
    let ask = asked(&mut window.profile).await;
    assert_eq!(ask.usernames, ["ada", "grace"]);
    window
        .profile
        .allow_login_fill(ask.request, SigninScope::ThisTime, Some("grace"))
        .await
        .unwrap();
    ended(&mut window.profile).await;
    let (client, first) = done(filling).await;
    agent.client = client;
    let first = first.unwrap();
    assert_eq!(
        (first.field, &*first.username, &*first.value),
        (LoginField::Username, "grace", "grace")
    );
    assert_eq!(env.logins.filled_usernames(), ["grace"]);
    assert!(env.logins.filled().is_empty(), "no password on step 1");

    // Step 2, on a new document: the same login, no prompt.
    to_password_page(&env, &mut agent, "password").await;
    let second = agent
        .client
        .signin()
        .fill_login(&agent.tab, &agent.field)
        .await
        .unwrap();
    assert_eq!((&*second.username, &*second.value), ("grace", "[secret]"));
    assert!(quiet(&mut window.profile).await);
    assert_eq!(env.logins.filled(), [("grace".into(), GRACE.into())]);
    for reply in [format!("{first:?}"), format!("{second:?}")] {
        assert!(!reply.contains(GRACE), "{reply}");
    }
}

#[tokio::test]
async fn a_remembered_login_that_was_deleted_is_asked_for_again() {
    let env = start().await;
    env.logins.save(ORIGIN, "example.test", "grace", GRACE);
    env.logins
        .save(ORIGIN, "example.test", "linus", "linus-password-77de");
    env.logins.set_username_field(true);
    let mut window = env.window().await;
    let mut agent = window.agent(&env).await;
    let (mut agent_after, _) = allowed(&mut window, agent, SigninScope::Site, Some("grace")).await;

    env.logins.remove(ORIGIN, "grace");
    to_password_page(&env, &mut agent_after, "password").await;
    agent = agent_after;
    let filling = fill(agent.client, &agent.tab, &agent.field);
    let ask = asked(&mut window.profile).await;
    assert_eq!(ask.approved, Some(SigninScope::Site));
    assert_eq!(ask.usernames, ["ada", "linus"]);
    window
        .profile
        .allow_login_fill(ask.request, SigninScope::Site, Some("linus"))
        .await
        .unwrap();
    ended(&mut window.profile).await;
    let (_client, filled) = done(filling).await;
    assert_eq!(filled.unwrap().username, "linus");
    assert_eq!(env.logins.filled()[0].0, "linus");
}

#[tokio::test]
async fn another_grant_does_not_inherit_the_remembered_login() {
    let env = start().await;
    env.logins.save(ORIGIN, "example.test", "grace", GRACE);
    let mut window = env.window().await;
    let first = window.agent(&env).await;
    let (_first, picked) = allowed(&mut window, first, SigninScope::Site, Some("grace")).await;
    assert_eq!(picked.username, "grace");

    let second = window.join(&env, "Second", None, JoinScope::ThisTime).await;
    let filling = fill(second.client, &second.tab, &second.field);
    let ask = asked(&mut window.profile).await;
    assert_eq!((ask.name.as_str(), ask.approved), ("Second", None));
    assert_eq!(ask.usernames, ["ada", "grace"]);
    window.profile.deny_login_fill(ask.request).await.unwrap();
    ended(&mut window.profile).await;
    assert_eq!(code(done(filling).await.1), Some(ErrorCode::SigninDenied));
}

#[tokio::test]
async fn a_project_approval_remembers_the_pick_per_site() {
    let env = start().await;
    env.logins.save(ORIGIN, "example.test", "grace", GRACE);
    let mut window = env.window().await;
    let agent = window
        .join(&env, "One", Some("/work/app"), JoinScope::ThisTime)
        .await;
    let (mut agent, _) = allowed(&mut window, agent, SigninScope::Project, Some("grace")).await;
    let again = agent
        .client
        .signin()
        .fill_login(&agent.tab, &agent.field)
        .await
        .unwrap();
    assert_eq!(again.username, "grace");
    assert!(quiet(&mut window.profile).await);
}

#[tokio::test]
async fn nothing_is_filled_without_a_saved_login_or_into_another_kind_of_field() {
    let env = start().await;
    let mut window = env.window().await;
    let mut agent = window.agent(&env).await;

    agent
        .client
        .navigate(&agent.tab, "https://other.test/login")
        .await
        .unwrap();
    agent.field = field_ref(&mut agent.client, &agent.tab).await;
    let refused = agent
        .client
        .signin()
        .fill_login(&agent.tab, &agent.field)
        .await;
    assert_eq!(code(refused), Some(ErrorCode::NoSavedLogin));

    agent.client.navigate(&agent.tab, PAGE).await.unwrap();
    agent.field = field_ref(&mut agent.client, &agent.tab).await;
    env.logins.set_password_field(false);
    let refused = agent
        .client
        .signin()
        .fill_login(&agent.tab, &agent.field)
        .await;
    assert_eq!(code(refused), Some(ErrorCode::NotInteractable));
    env.logins.set_password_field(true);

    let refused = agent.client.signin().fill_login(&agent.tab, "e999").await;
    assert_eq!(code(refused), Some(ErrorCode::StaleRef));
    assert!(quiet(&mut window.profile).await);
    assert!(env.logins.filled().is_empty());
}

#[tokio::test]
async fn only_a_grant_in_a_profile_window_fills_and_only_the_profile_host_answers() {
    let env = start().await;
    let mut window = env.window().await;
    let agent = window.agent(&env).await;

    // A workspace token handed out by hand, and the window's host.
    let mut by_hand = env.client(&window.grant.token).await;
    let refused = by_hand.signin().fill_login(&agent.tab, &agent.field).await;
    assert_eq!(code(refused), Some(ErrorCode::Forbidden));
    let refused = window
        .host
        .signin()
        .fill_login(&agent.tab, &agent.field)
        .await;
    assert_eq!(code(refused), Some(ErrorCode::Forbidden));
    let mut owner = env.client(&env.owner).await;
    let refused = owner.signin().fill_login(&agent.tab, &agent.field).await;
    assert_eq!(code(refused), Some(ErrorCode::Forbidden));

    // A window that is not the profile's.
    env.service.set_auto_allow_join(true);
    let other = env
        .client(&env.owner)
        .await
        .create_workspace()
        .await
        .unwrap();
    let _requests = env
        .client(&other.host_token)
        .await
        .subscribe()
        .await
        .unwrap();
    let mut host = env.client(&other.host_token).await;
    host.browser().set_joinable(Some("Other")).await.unwrap();
    let joined = Client::pair(&env.socket)
        .await
        .unwrap()
        .request_join(&other.workspace, "agent")
        .await
        .unwrap();
    let mut plain = env.client(&joined.token).await;
    let tab = plain.open_tab(Some(PAGE)).await.unwrap();
    let field = field_ref(&mut plain, &tab).await;
    let refused = plain.signin().fill_login(&tab, &field).await;
    assert_eq!(code(refused), Some(ErrorCode::Forbidden));
    assert!(env.logins.filled().is_empty());

    // Answers: not an agent's, not a workspace's, not the owner's.
    for token in [&env.owner, &agent.token, &window.grant.host_token] {
        assert_eq!(
            raw_answer(&env, token).await,
            Some(ErrorCode::Forbidden),
            "{token}"
        );
    }
}

/// What a connection with `token` gets for an `answer_login_fill`, sent
/// raw: an SDK client has no such call.
async fn raw_answer(env: &Env, token: &str) -> Option<ErrorCode> {
    use clast_browser_protocol::{ClientMessage, Op, Outcome, PROTOCOL_VERSION, ServerMessage};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let (read, mut write) = clast_browser_os::local::Stream::connect(&env.socket)
        .await
        .unwrap()
        .into_split();
    let mut read = BufReader::new(read);
    let hello = ClientMessage::Hello {
        protocol: PROTOCOL_VERSION,
        token: token.to_owned(),
    };
    let answer = ClientMessage::Request {
        id: 1,
        action: None,
        op: Op::AnswerLoginFill {
            request: 1,
            allow: false,
            scope: None,
            username: None,
        },
    };
    let mut line = String::new();
    for message in [hello, answer] {
        let mut out = serde_json::to_vec(&message).unwrap();
        out.push(b'\n');
        write.write_all(&out).await.unwrap();
        line.clear();
        read.read_line(&mut line).await.unwrap();
    }
    match serde_json::from_str(&line).unwrap() {
        ServerMessage::Response {
            result: Outcome::Err(e),
            ..
        } => Some(e.code),
        _ => None,
    }
}

#[tokio::test]
async fn a_denial_a_timeout_a_gone_requester_and_a_gone_host_each_end_a_request() {
    let env = start().await;
    let mut window = env.window().await;
    let first = window.agent(&env).await;
    let second = window.join(&env, "Second", None, JoinScope::ThisTime).await;
    let third = window.join(&env, "Third", None, JoinScope::ThisTime).await;
    let fourth = window.join(&env, "Fourth", None, JoinScope::ThisTime).await;

    let filling = fill(first.client, &first.tab, &first.field);
    let ask = asked(&mut window.profile).await;
    window.profile.deny_login_fill(ask.request).await.unwrap();
    assert_eq!(ended(&mut window.profile).await, JoinEnd::Denied);
    assert_eq!(code(done(filling).await.1), Some(ErrorCode::SigninDenied));

    env.service.set_join_timeout(Duration::from_millis(200));
    let filling = fill(second.client, &second.tab, &second.field);
    asked(&mut window.profile).await;
    assert_eq!(ended(&mut window.profile).await, JoinEnd::Timeout);
    assert_eq!(code(done(filling).await.1), Some(ErrorCode::SigninTimeout));
    env.service.set_join_timeout(Duration::from_secs(60));

    // The agent hangs up while the person looks at the prompt.
    let filling = fill(third.client, &third.tab, &third.field);
    let ask = asked(&mut window.profile).await;
    filling.abort();
    assert_eq!(ended(&mut window.profile).await, JoinEnd::RequesterGone);
    let late = window
        .profile
        .allow_login_fill(ask.request, SigninScope::Site, None)
        .await;
    assert_eq!(code(late), Some(ErrorCode::UnknownSignin));
    assert!(env.approvals().await.is_empty());

    let filling = fill(fourth.client, &fourth.tab, &fourth.field);
    asked(&mut window.profile).await;
    drop(window.profile);
    assert_eq!(code(done(filling).await.1), Some(ErrorCode::HostGone));
    assert!(env.approvals().await.is_empty());
    assert!(env.logins.filled().is_empty());
}

#[tokio::test]
async fn a_page_that_navigates_or_swaps_its_field_while_the_prompt_is_open_is_not_filled() {
    let env = start().await;
    let mut window = env.window().await;
    let agent = window.agent(&env).await;
    let mut other = env.client(&agent.token).await;

    // Navigates to another document of the same origin.
    let filling = fill(agent.client, &agent.tab, &agent.field);
    let ask = asked(&mut window.profile).await;
    other
        .navigate(&agent.tab, "https://example.test/other")
        .await
        .unwrap();
    window
        .profile
        .allow_login_fill(ask.request, SigninScope::Site, None)
        .await
        .unwrap();
    let (client, filled) = done(filling).await;
    assert_eq!(code(filled), Some(ErrorCode::StaleRef));
    assert!(env.logins.filled().is_empty());

    // Replaces the field without navigating. The site approval now covers
    // the fill, so there is no prompt to wait in: the swap happens between
    // the bind and the fill through the engine's own seam.
    let field = field_ref(&mut other, &agent.tab).await;
    let mut client = client;
    client
        .signin()
        .fill_login(&agent.tab, &field)
        .await
        .unwrap();
    assert_eq!(env.logins.filled().len(), 1);
    drop(window.profile);
    drop(client);
}

#[tokio::test]
async fn a_field_replaced_while_the_prompt_is_open_is_not_filled() {
    let env = start().await;
    env.logins.save(ORIGIN, "example.test", "grace", GRACE);
    let mut window = env.window().await;
    let agent = window.agent(&env).await;

    let filling = fill(agent.client, &agent.tab, &agent.field);
    let ask = asked(&mut window.profile).await;
    env.logins.replace_field();
    window
        .profile
        .allow_login_fill(ask.request, SigninScope::ThisTime, Some("ada"))
        .await
        .unwrap();
    assert_eq!(code(done(filling).await.1), Some(ErrorCode::StaleRef));
    assert!(env.logins.filled().is_empty());
}

/// #831: the person had the tab while the fill waited, and may have left
/// another page or field there.
#[tokio::test]
async fn a_tab_taken_and_handed_back_while_the_prompt_is_open_is_not_filled() {
    let env = start().await;
    let mut window = env.window().await;
    let agent = window.agent(&env).await;

    let filling = fill(agent.client, &agent.tab, &agent.field);
    let ask = asked(&mut window.profile).await;
    let host = &mut window.host;
    host.browser().take_over(&agent.tab).await.unwrap();
    host.browser().hand_back(&agent.tab).await.unwrap();
    window
        .profile
        .allow_login_fill(ask.request, SigninScope::Site, None)
        .await
        .unwrap();
    let (_, filled) = done(filling).await;
    assert_eq!(code(filled), Some(ErrorCode::UnderHumanControl));
    assert!(env.logins.filled().is_empty());
}

#[tokio::test]
async fn a_revoked_grant_or_approval_while_the_prompt_is_open_fills_nothing() {
    let env = start().await;
    env.logins.save(ORIGIN, "example.test", "grace", GRACE);
    let mut window = env.window().await;
    let agent = window.agent(&env).await;

    // The grant ends while the person decides.
    let filling = fill(agent.client, &agent.tab, &agent.field);
    let ask = asked(&mut window.profile).await;
    window
        .host
        .browser()
        .revoke_grant(None, &agent.grant)
        .await
        .unwrap();
    assert_eq!(ended(&mut window.profile).await, JoinEnd::RequesterGone);
    let _ = window
        .profile
        .allow_login_fill(ask.request, SigninScope::Site, Some("ada"))
        .await;
    assert!(done(filling).await.1.is_err());
    assert!(env.logins.filled().is_empty());
    assert!(env.approvals().await.is_empty());

    // The approval ends while the person picks a login. The remembered one
    // is gone, so the approval alone does not answer.
    env.logins
        .save(ORIGIN, "example.test", "linus", "linus-password-77de");
    let agent = window.agent(&env).await;
    let (mut agent, _) = allowed(&mut window, agent, SigninScope::Site, Some("ada")).await;
    env.logins.remove(ORIGIN, "ada");
    let approval = env.approvals().await.remove(0).approval;
    let filling = fill(agent.client, &agent.tab, &agent.field);
    let ask = asked(&mut window.profile).await;
    assert_eq!(ask.approved, Some(SigninScope::Site));
    let mut owner = env.client(&env.owner).await;
    owner.signin().revoke_site_signin(&approval).await.unwrap();
    window
        .profile
        .allow_login_fill(ask.request, SigninScope::Site, Some("grace"))
        .await
        .unwrap();
    let (client, filled) = done(filling).await;
    assert_eq!(code(filled), Some(ErrorCode::ApprovalEnded));
    agent.client = client;
    assert_eq!(env.logins.filled().len(), 1, "only the first fill ran");
}

#[tokio::test]
async fn a_revoked_approval_asks_again_and_a_revoked_grant_takes_its_approvals() {
    let env = start().await;
    let mut window = env.window().await;
    let agent = window.agent(&env).await;
    let (agent, _) = allowed(&mut window, agent, SigninScope::Site, None).await;
    let approval = env.approvals().await.remove(0).approval;

    let mut owner = env.client(&env.owner).await;
    owner.signin().revoke_site_signin(&approval).await.unwrap();
    assert!(env.approvals().await.is_empty());
    let (agent, _) = allowed(&mut window, agent, SigninScope::Site, None).await;
    assert_eq!(env.approvals().await.len(), 1);

    window
        .host
        .browser()
        .revoke_grant(None, &agent.grant)
        .await
        .unwrap();
    assert!(env.approvals().await.is_empty());
}

#[tokio::test]
async fn this_time_ends_once_no_connection_held_the_grant_for_the_idle_limit() {
    let env = start().await;
    let idle = Duration::from_millis(400);
    env.service
        .set_this_time_limits(idle, Duration::from_secs(60));
    let mut window = env.window().await;
    // An "always for this project" grant outlives its connections, so only
    // the fill approval's own "this time" ends.
    let agent = window
        .join(&env, "Claude Code", Some("/work/app"), JoinScope::Project)
        .await;
    let (agent, _) = allowed(&mut window, agent, SigninScope::ThisTime, None).await;
    assert_eq!(env.approvals().await.len(), 1);

    // Held past the idle limit keeps it; letting go ends it after.
    tokio::time::sleep(idle * 2).await;
    assert_eq!(env.approvals().await.len(), 1);
    let Agent {
        client,
        token,
        tab,
        field,
        ..
    } = agent;
    drop(client);
    tokio::time::sleep(idle * 3).await;
    assert!(env.approvals().await.is_empty());

    let mut again = env.client(&token).await;
    let filling = {
        let (tab, field) = (tab.clone(), field.clone());
        tokio::spawn(async move { again.signin().fill_login(&tab, &field).await })
    };
    let ask = asked(&mut window.profile).await;
    assert_eq!(ask.approved, None);
    window.profile.deny_login_fill(ask.request).await.unwrap();
    assert!(filling.await.unwrap().is_err());
}

#[tokio::test]
async fn the_password_appears_in_no_reply_event_snapshot_journal_or_listing() {
    let env = start().await;
    // The username step, then a covered password step.
    env.logins.set_username_field(true);
    let mut window = env.window().await;
    let mut agent = window.agent(&env).await;
    let mut watcher = env.client(&agent.token).await.subscribe().await.unwrap();

    let mut seen = String::new();
    let filling = fill(agent.client, &agent.tab, &agent.field);
    let ask = asked(&mut window.profile).await;
    assert_eq!(ask.field, LoginField::Username);
    seen += &format!("{ask:?}");
    window
        .profile
        .allow_login_fill(ask.request, SigninScope::Site, None)
        .await
        .unwrap();
    let end = next(&mut window.profile).await;
    seen += &serde_json::to_string(&end).unwrap();
    let (client, filled) = done(filling).await;
    agent.client = client;
    let filled = filled.unwrap();
    assert_eq!(
        (filled.field, &*filled.value),
        (LoginField::Username, "ada")
    );
    seen += &format!("{filled:?}");
    assert!(env.logins.filled().is_empty());
    to_password_page(&env, &mut agent, "password").await;
    let filled = agent
        .client
        .signin()
        .fill_login(&agent.tab, &agent.field)
        .await
        .unwrap();
    assert_eq!(
        (filled.field, &*filled.value),
        (LoginField::Password, "[secret]")
    );
    seen += &format!("{filled:?}");
    let mut client = agent.client;
    assert_eq!(env.logins.filled(), [("ada".into(), ADA.into())]);

    let snapshot = client.snapshot(&agent.tab).await.unwrap();
    assert!(snapshot.content.text.contains("[secret]"));
    seen += &serde_json::to_string(&snapshot).unwrap();
    seen += &serde_json::to_string(&env.approvals().await).unwrap();
    // The events the workspace sent while the fill ran.
    client
        .navigate(&agent.tab, "https://example.test/next")
        .await
        .unwrap();
    while let Ok(Ok(Some(event))) = timeout(Duration::from_millis(300), watcher.next()).await {
        seen += &serde_json::to_string(&event).unwrap();
    }
    while let Ok(Ok(Some(event))) =
        timeout(Duration::from_millis(100), window.requests.next()).await
    {
        seen += &serde_json::to_string(&event).unwrap();
    }
    env.service.flush_journal().await;
    let mut owner = env.client(&env.owner).await;
    let (events, _) = owner
        .automation()
        .journal_show(&window.grant.workspace, None)
        .await
        .unwrap();
    assert!(events.iter().any(|e| e.op == "fill_login"), "{events:?}");
    seen += &serde_json::to_string(&events).unwrap();
    seen += &files(&env.dir.path().join("files"));

    assert!(!seen.contains(ADA), "{seen}");
    assert!(!seen.contains("ada-password"), "{seen}");
}

/// Every file under `dir`, as text.
fn files(dir: &Path) -> String {
    let mut text = String::new();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            text += &files(&path);
        } else if let Ok(read) = std::fs::read_to_string(&path) {
            text += &read;
        }
    }
    text
}

#[tokio::test]
async fn a_dev_server_login_fills_on_localhost_and_an_ip_address() {
    let env = start().await;
    env.logins
        .save("http://localhost:5173", "localhost", "dev", "dev-pw");
    env.logins
        .save("http://127.0.0.1:8080", "127.0.0.1", "ip", "ip-pw");
    let mut window = env.window().await;
    let mut agent = window.agent(&env).await;
    for (url, site) in [
        ("http://localhost:5173/login", "localhost"),
        ("http://127.0.0.1:8080/login", "127.0.0.1"),
    ] {
        agent.client.navigate(&agent.tab, url).await.unwrap();
        agent.field = field_ref(&mut agent.client, &agent.tab).await;
        let filling = fill(agent.client, &agent.tab, &agent.field);
        let ask = asked(&mut window.profile).await;
        assert_eq!(ask.site, site);
        window
            .profile
            .allow_login_fill(ask.request, SigninScope::Site, None)
            .await
            .unwrap();
        ended(&mut window.profile).await;
        let (client, filled) = done(filling).await;
        assert_eq!(filled.unwrap().site, site);
        agent.client = client;
    }
}

/// A project approval is not limited to the site it was made on, as for a
/// site sign-in, and its entry names no site.
#[tokio::test]
async fn a_project_approval_covers_another_site_and_lists_no_site() {
    let env = start().await;
    env.logins
        .save("https://other.test", "other.test", "bob", "bob-pw");
    let mut window = env.window().await;
    let mut agent = window
        .join(&env, "Claude Code", Some("/work/app"), JoinScope::ThisTime)
        .await;
    let (mut agent2, _) = allowed(&mut window, agent, SigninScope::Project, None).await;
    let approvals = env.approvals().await;
    assert_eq!(approvals[0].site, None);
    assert_eq!(approvals[0].kind, SigninKind::LoginFill);

    agent2
        .client
        .navigate(&agent2.tab, "https://other.test/login")
        .await
        .unwrap();
    let field = field_ref(&mut agent2.client, &agent2.tab).await;
    let filled = agent2
        .client
        .signin()
        .fill_login(&agent2.tab, &field)
        .await
        .unwrap();
    assert_eq!((&*filled.site, &*filled.username), ("other.test", "bob"));
    assert!(quiet(&mut window.profile).await);
    agent = agent2;
    drop(agent);
}
