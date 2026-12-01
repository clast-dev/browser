//! #106: an agent in a headless workspace asks for the person's sign-in to
//! one site; the profile host answers with the site's cookies, which land
//! in the workspace's browser. The SDK against a running service whose fake
//! engine keeps cookies in jars the test reads.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use clast_browser_engine::fake::{CookieEngine, FakeJars};
use clast_browser_sdk::{
    Client, CookieSameSite, ErrorCode, Event, JoinEnd, ProfileHost, SigninScope, SiteCookie,
    SiteSignin,
};
use clast_browser_service::Service;
use tokio::task::JoinHandle;
use tokio::time::timeout;

struct Env {
    socket: PathBuf,
    owner: String,
    service: Arc<Service<CookieEngine>>,
    jars: FakeJars,
    _dir: tempfile::TempDir,
}

async fn start() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("browser.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let jars = FakeJars::default();
    let (service, owner) = Service::new(CookieEngine(jars.clone()), dir.path().join("files"));
    tokio::spawn(service.clone().serve(listener));
    Env {
        socket,
        owner,
        service,
        jars,
        _dir: dir,
    }
}

impl Env {
    async fn client(&self, token: &str) -> Client {
        Client::connect(&self.socket, token).await.unwrap()
    }

    async fn host(&self) -> ProfileHost {
        self.client(&self.owner)
            .await
            .attach_profile()
            .await
            .unwrap()
    }

    /// A new workspace and an agent connection to it.
    async fn agent(&self) -> (String, Client) {
        let grant = self
            .client(&self.owner)
            .await
            .create_workspace()
            .await
            .unwrap();
        (grant.workspace, self.client(&grant.token).await)
    }

    /// The names and values of the `n`th workspace's cookies, sorted.
    fn jar(&self, n: usize) -> Vec<(String, String)> {
        let mut jar: Vec<_> = self
            .jars
            .cookies(n)
            .into_iter()
            .map(|c| (c.name, c.value))
            .collect();
        jar.sort();
        jar
    }

    async fn approvals(&self) -> Vec<clast_browser_sdk::SigninEntry> {
        let mut owner = self.client(&self.owner).await;
        owner.list_site_signins().await.unwrap()
    }
}

type Asked = JoinHandle<clast_browser_sdk::Result<SiteSignin>>;

/// Sends the agent's request in the background.
fn ask(mut agent: Client, site: &str, project: Option<&str>) -> Asked {
    let (site, project) = (site.to_owned(), project.map(str::to_owned));
    tokio::spawn(async move { agent.request_site_signin(&site, project.as_deref()).await })
}

async fn next(host: &mut ProfileHost) -> Event {
    timeout(Duration::from_secs(5), host.next())
        .await
        .expect("an event in time")
        .unwrap()
        .expect("the connection stays open")
}

/// The next request's id, workspace, site and covering approval.
async fn requested(host: &mut ProfileHost) -> (u64, String, String, Option<SigninScope>) {
    match next(host).await {
        Event::SiteSigninRequested {
            request,
            workspace,
            site,
            approved,
            ..
        } => (request, workspace, site, approved),
        other => panic!("expected a site sign-in request, got {other:?}"),
    }
}

async fn ended(host: &mut ProfileHost) -> JoinEnd {
    match next(host).await {
        Event::SiteSigninEnded { reason, .. } => reason,
        other => panic!("expected the request's end, got {other:?}"),
    }
}

fn cookie(name: &str, value: &str, domain: &str) -> SiteCookie {
    SiteCookie {
        name: name.into(),
        value: value.into(),
        domain: domain.into(),
        path: "/".into(),
        expires: None,
        secure: true,
        http_only: true,
        same_site: Some(CookieSameSite::Lax),
    }
}

async fn answered(asked: Asked) -> clast_browser_sdk::Result<SiteSignin> {
    timeout(Duration::from_secs(5), asked)
        .await
        .expect("an answer in time")
        .unwrap()
}

fn code<T>(result: clast_browser_sdk::Result<T>) -> Option<ErrorCode> {
    result.err().and_then(|e| e.code())
}

/// Asks for `site` and allows it for `scope` with `cookies`.
async fn copied(
    host: &mut ProfileHost,
    agent: Client,
    site: &str,
    project: Option<&str>,
    scope: SigninScope,
    cookies: Vec<SiteCookie>,
) -> SiteSignin {
    let asked = ask(agent, site, project);
    let (request, ..) = requested(host).await;
    host.allow_site_signin(request, scope, cookies)
        .await
        .unwrap();
    assert_eq!(ended(host).await, JoinEnd::Allowed);
    answered(asked).await.unwrap()
}

#[tokio::test]
async fn without_a_profile_host_a_request_is_unavailable_and_a_site_is_a_registrable_domain() {
    let env = start().await;
    let (_, mut agent) = env.agent().await;
    let refused = agent.request_site_signin("example.test", None).await;
    assert_eq!(code(refused), Some(ErrorCode::HostUnavailable));

    let _host = env.host().await;
    for bad in ["auth.example.test", "test", "Example.test", "example.test."] {
        let refused = agent.request_site_signin(bad, None).await;
        assert_eq!(code(refused), Some(ErrorCode::BadRequest), "{bad}");
    }
}

#[tokio::test]
async fn an_approved_copy_lands_in_the_workspace_and_counts_what_it_holds() {
    let env = start().await;
    let mut host = env.host().await;
    let (workspace, agent) = env.agent().await;
    env.jars.refuse("blocked");

    let asked = ask(agent, "example.test", None);
    let (request, asking, site, approved) = requested(&mut host).await;
    assert_eq!(
        (asking, site, approved),
        (workspace.clone(), "example.test".into(), None)
    );
    let cookies = vec![
        cookie("sid", "one", "auth.example.test"),
        cookie("pref", "two", ".example.test"),
        cookie("blocked", "three", "example.test"),
        // Not the site's: never written.
        cookie("elsewhere", "four", "other.test"),
    ];
    host.allow_site_signin(request, SigninScope::ThisTime, cookies)
        .await
        .unwrap();
    assert_eq!(ended(&mut host).await, JoinEnd::Allowed);
    let copy = answered(asked).await.unwrap();
    assert_eq!(copy.scope, SigninScope::ThisTime);
    assert_eq!(copy.copied, 2);
    assert_eq!(copy.refused, ["blocked", "elsewhere"]);
    assert_eq!(
        env.jar(0),
        [("pref".into(), "two".into()), ("sid".into(), "one".into())]
    );

    let approvals = env.approvals().await;
    assert_eq!(approvals.len(), 1);
    assert_eq!(approvals[0].workspace, workspace);
    assert_eq!(approvals[0].site.as_deref(), Some("example.test"));
}

#[tokio::test]
async fn a_denial_a_timeout_a_gone_requester_and_a_gone_host_each_end_a_request() {
    let env = start().await;
    let mut host = env.host().await;

    let (_, agent) = env.agent().await;
    let asked = ask(agent, "example.test", None);
    let (request, ..) = requested(&mut host).await;
    host.deny_site_signin(request).await.unwrap();
    assert_eq!(ended(&mut host).await, JoinEnd::Denied);
    assert_eq!(code(answered(asked).await), Some(ErrorCode::SigninDenied));

    env.service.set_join_timeout(Duration::from_millis(200));
    let (_, agent) = env.agent().await;
    let asked = ask(agent, "example.test", None);
    requested(&mut host).await;
    assert_eq!(ended(&mut host).await, JoinEnd::Timeout);
    assert_eq!(code(answered(asked).await), Some(ErrorCode::SigninTimeout));
    env.service.set_join_timeout(Duration::from_secs(60));

    // The agent hangs up while the person looks at the prompt.
    let (_, agent) = env.agent().await;
    let asked = ask(agent, "example.test", None);
    let (request, ..) = requested(&mut host).await;
    asked.abort();
    assert_eq!(ended(&mut host).await, JoinEnd::RequesterGone);
    let late = host
        .allow_site_signin(
            request,
            SigninScope::Site,
            vec![cookie("sid", "1", "example.test")],
        )
        .await;
    assert_eq!(code(late), Some(ErrorCode::UnknownSignin));
    assert!(env.approvals().await.is_empty());

    let (_, agent) = env.agent().await;
    let asked = ask(agent, "example.test", None);
    requested(&mut host).await;
    drop(host);
    assert_eq!(code(answered(asked).await), Some(ErrorCode::HostGone));
    assert!(env.approvals().await.is_empty());
}

#[tokio::test]
async fn an_empty_export_and_an_all_refused_copy_are_errors() {
    let env = start().await;
    let mut host = env.host().await;
    env.jars.refuse("blocked");

    let (_, agent) = env.agent().await;
    let asked = ask(agent, "example.test", None);
    let (request, ..) = requested(&mut host).await;
    host.allow_site_signin(request, SigninScope::ThisTime, Vec::new())
        .await
        .unwrap();
    ended(&mut host).await;
    assert_eq!(code(answered(asked).await), Some(ErrorCode::NothingToCopy));

    let (_, agent) = env.agent().await;
    let asked = ask(agent, "example.test", None);
    let (request, ..) = requested(&mut host).await;
    let cookies = vec![cookie("blocked", "1", "example.test")];
    host.allow_site_signin(request, SigninScope::ThisTime, cookies)
        .await
        .unwrap();
    let refused = answered(asked).await.err().unwrap();
    assert_eq!(refused.code(), Some(ErrorCode::CookiesRefused));
    assert!(refused.to_string().contains("blocked"), "{refused}");
}

/// "Always for this site" covers its workspace and site; "always for this
/// project" any site of any workspace reporting the project.
#[tokio::test]
async fn scopes_cover_later_requests_by_their_keys() {
    let env = start().await;
    let mut host = env.host().await;
    let grant = env
        .client(&env.owner)
        .await
        .create_workspace()
        .await
        .unwrap();
    let agent = || env.client(&grant.token);
    let sid = || vec![cookie("sid", "1", "example.test")];

    let first = copied(
        &mut host,
        agent().await,
        "example.test",
        None,
        SigninScope::Site,
        sid(),
    );
    assert_eq!(first.await.copied, 1);
    // The same workspace and site: no prompt, whatever it reports.
    let asked = ask(agent().await, "example.test", Some("/elsewhere"));
    let (request, _, _, approved) = requested(&mut host).await;
    assert_eq!(approved, Some(SigninScope::Site));
    host.allow_site_signin(request, SigninScope::ThisTime, sid())
        .await
        .unwrap();
    ended(&mut host).await;
    assert_eq!(answered(asked).await.unwrap().scope, SigninScope::Site);
    // Another site, or another workspace: asked.
    let asked = ask(agent().await, "other.test", None);
    assert_eq!(requested(&mut host).await.3, None);
    asked.abort();
    ended(&mut host).await;
    let (_, other) = env.agent().await;
    let asked = ask(other, "example.test", None);
    assert_eq!(requested(&mut host).await.3, None);
    asked.abort();
    ended(&mut host).await;

    // "Always for this project" needs a project.
    let asked = ask(agent().await, "third.test", None);
    let (request, ..) = requested(&mut host).await;
    let refused = host
        .allow_site_signin(request, SigninScope::Project, sid())
        .await;
    assert_eq!(code(refused), Some(ErrorCode::BadRequest));
    host.deny_site_signin(request).await.unwrap();
    ended(&mut host).await;
    assert!(answered(asked).await.is_err());

    let project = Some("/work/project");
    let cookies = vec![cookie("a", "1", "a.test")];
    copied(
        &mut host,
        agent().await,
        "a.test",
        project,
        SigninScope::Project,
        cookies,
    )
    .await;
    let (_, other) = env.agent().await;
    let asked = ask(other, "b.test", project);
    assert_eq!(requested(&mut host).await.3, Some(SigninScope::Project));
    asked.abort();
    ended(&mut host).await;
    let (_, other) = env.agent().await;
    let asked = ask(other, "b.test", None);
    assert_eq!(requested(&mut host).await.3, None);
    asked.abort();
    ended(&mut host).await;

    let mut scopes: Vec<_> = env
        .approvals()
        .await
        .into_iter()
        .map(|a| (a.scope, a.site))
        .collect();
    scopes.sort_by_key(|(_, site)| site.clone());
    assert_eq!(
        scopes,
        [
            (SigninScope::Project, None),
            (SigninScope::Site, Some("example.test".into()))
        ]
    );
}

/// An MCP reconnect holds "this time" with a `resume_session` token; once
/// no connection to the workspace has been open for the idle limit, the
/// approval ends and its cookies leave the workspace.
#[tokio::test]
async fn this_time_survives_a_resumed_reconnect_and_ends_idle_after_the_last_connection() {
    let env = start().await;
    let idle = Duration::from_millis(400);
    env.service
        .set_this_time_limits(idle, Duration::from_secs(60));
    let mut host = env.host().await;
    let mut owner = env.client(&env.owner).await;
    let made = owner.create_keyed_workspace("thread-a").await.unwrap();
    let agent = env.client(&made.token).await;
    // A connection to another workspace never holds it.
    let (_, _elsewhere) = env.agent().await;

    let cookies = vec![cookie("sid", "1", "example.test")];
    copied(
        &mut host,
        agent,
        "example.test",
        None,
        SigninScope::ThisTime,
        cookies,
    )
    .await;
    tokio::time::sleep(idle / 4).await;
    let resumed = owner.resume_session("thread-a").await.unwrap().unwrap();
    let mut again = env.client(&resumed.token).await;
    tokio::time::sleep(idle * 2).await;
    again.list_tabs().await.unwrap();
    assert_eq!(env.approvals().await.len(), 1, "held by the resumed token");
    assert_eq!(env.jar(0).len(), 1);

    drop(again);
    tokio::time::sleep(idle * 3).await;
    assert!(env.approvals().await.is_empty());
    assert!(env.jar(0).is_empty(), "its cookies are gone");
}

/// Revoking an approval while a later approval's copy of the same cookie
/// runs leaves that copy's cookie: the later copy owns it. A copy still
/// waiting when its own approval ends writes nothing.
#[tokio::test]
async fn a_revocation_during_a_later_copy_leaves_that_copy_and_discards_its_own() {
    let env = start().await;
    let mut host = env.host().await;
    let grant = env
        .client(&env.owner)
        .await
        .create_workspace()
        .await
        .unwrap();
    let agent = || env.client(&grant.token);
    let sid = |value: &str| vec![cookie("sid", value, "example.test")];
    let project = Some("/work/project");
    copied(
        &mut host,
        agent().await,
        "example.test",
        project,
        SigninScope::Project,
        sid("first"),
    )
    .await;
    env.jars.writing().await;
    let first = env.approvals().await[0].approval.clone();

    // A later approval of the same site copies the same cookie, held at
    // its write.
    let gate = env.jars.hold().await;
    let later = ask(agent().await, "example.test", None);
    let (request, _, _, approved) = requested(&mut host).await;
    assert_eq!(approved, None);
    host.allow_site_signin(request, SigninScope::Site, sid("second"))
        .await
        .unwrap();
    ended(&mut host).await;
    env.jars.writing().await;
    // A third copy, under its own approval, waits behind it.
    let third = ask(agent().await, "other.test", None);
    let (request, ..) = requested(&mut host).await;
    host.allow_site_signin(
        request,
        SigninScope::Site,
        vec![cookie("t", "1", "other.test")],
    )
    .await
    .unwrap();
    ended(&mut host).await;
    let pending = env
        .approvals()
        .await
        .into_iter()
        .find(|a| a.site.as_deref() == Some("other.test"))
        .unwrap()
        .approval;

    // Each revocation waits for the copies ahead of its cleanup.
    let mut revocations = Vec::new();
    for approval in [first, pending] {
        let mut owner = env.client(&env.owner).await;
        revocations.push(tokio::spawn(async move {
            owner.revoke_site_signin(&approval).await.unwrap();
        }));
    }
    // Both approvals end before the copies go on.
    timeout(Duration::from_secs(5), async {
        while env.approvals().await.len() > 1 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    drop(gate);
    assert_eq!(answered(later).await.unwrap().copied, 1);
    assert_eq!(code(answered(third).await), Some(ErrorCode::SigninDenied));
    for revoked in revocations {
        revoked.await.unwrap();
    }
    assert_eq!(env.jar(0), [("sid".into(), "second".into())]);

    let mut owner = env.client(&env.owner).await;
    let later = env.approvals().await[0].approval.clone();
    owner.revoke_site_signin(&later).await.unwrap();
    assert!(env.jar(0).is_empty(), "gone once its owner ends");
    let unknown = owner.revoke_site_signin(&later).await;
    assert_eq!(code(unknown), Some(ErrorCode::UnknownSignin));
}

#[tokio::test]
async fn only_agents_ask_and_only_the_owner_manages_approvals() {
    let env = start().await;
    let _host = env.host().await;
    let grant = env
        .client(&env.owner)
        .await
        .create_workspace()
        .await
        .unwrap();
    let mut by_host = env.client(&grant.host_token).await;
    let asked = by_host.request_site_signin("example.test", None).await;
    assert_eq!(code(asked), Some(ErrorCode::Forbidden));
    let mut agent = env.client(&grant.token).await;
    assert_eq!(
        code(agent.list_site_signins().await),
        Some(ErrorCode::Forbidden)
    );
    assert_eq!(
        code(agent.revoke_site_signin("s1").await),
        Some(ErrorCode::Forbidden)
    );
    let mut owner = env.client(&env.owner).await;
    assert_eq!(
        code(owner.revoke_site_signin("s1").await),
        Some(ErrorCode::UnknownSignin)
    );
}
