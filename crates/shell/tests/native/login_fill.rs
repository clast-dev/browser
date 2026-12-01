//! An agent joined to a profile window fills a saved login (#107). The
//! window prompts as the profile host; the Keychain item stays in a test
//! security domain. The password reaches the page and nowhere else: not the
//! fill's reply, the session journal, the workspace's events or a snapshot.
//! A page that navigates, or replaces the field, while the prompt is open is
//! left alone.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use clast_browser_sdk::{Client, Endpoint, ErrorCode, Role, SigninKind, SigninScope, Tab};
use clast_browser_shell::logins::{Login, Site};
use clast_browser_shell::{LoginStore, Shell, open_shell};
use gpui::{AppContext as _, AsyncApp, Entity, WindowHandle};
use gpui_component::Root;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

const ADA_PASSWORD: &str = "ada-fixture-password-7c41";
const GRACE_PASSWORD: &str = "grace-fixture-password-e9d2";
const ALL: [&str; 2] = [ADA_PASSWORD, GRACE_PASSWORD];

const LOGIN_PAGE: &str = r#"<title>Sign in</title>
<form onsubmit="return false">
  <label>Email <input id="email" name="email" autocomplete="username"></label>
  <label>Password <input id="pw" type="password" name="pw"></label>
</form>
<script>
  // What the page itself receives: the fixture server records each change.
  const report = (field) => field.addEventListener('change', () =>
    fetch('/seen', { method: 'POST', body: field.id + '=' + field.value }));
  document.querySelectorAll('input').forEach(report);
  // The test can ask the page to replace its password field without a
  // navigation, as a single-page app re-renders a form, or to show it as text.
  setInterval(async () => {
    const command = await (await fetch('/poll')).text();
    const old = document.getElementById('pw');
    if (command === 'reveal') old.type = 'text';
    if (command !== 'swap') return;
    const fresh = old.cloneNode();
    old.replaceWith(fresh);
    report(fresh);
  }, 50);
</script>"#;

/// The login page, a record of what it received and the command the test
/// gave it.
#[derive(Clone, Default)]
struct Page {
    seen: Arc<Mutex<Vec<String>>>,
    command: Arc<Mutex<Option<&'static str>>>,
}

impl Page {
    fn seen(&self) -> Vec<String> {
        self.seen.lock().unwrap().clone()
    }

    /// `swap` replaces the password field, `reveal` turns it into text.
    fn tell(&self, command: &'static str) {
        *self.command.lock().unwrap() = Some(command);
    }

    /// Serves `/login` and `/other`, `/seen` (records the body) and `/poll`.
    async fn serve(&self) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let page = self.clone();
        tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let page = page.clone();
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    let mut chunk = [0; 4096];
                    let (head, body) = loop {
                        let n = stream.read(&mut chunk).await.unwrap_or(0);
                        request.extend_from_slice(&chunk[..n]);
                        let text = String::from_utf8_lossy(&request).into_owned();
                        let Some((head, body)) = text.split_once("\r\n\r\n") else {
                            if n == 0 {
                                return;
                            }
                            continue;
                        };
                        let length = head
                            .lines()
                            .find_map(|l| {
                                l.to_ascii_lowercase()
                                    .strip_prefix("content-length: ")?
                                    .parse()
                                    .ok()
                            })
                            .unwrap_or(0usize);
                        if body.len() >= length || n == 0 {
                            break (head.to_owned(), body.to_owned());
                        }
                    };
                    let line = head.lines().next().unwrap_or_default();
                    let (kind, body) = if line.starts_with("POST /seen") {
                        page.seen.lock().unwrap().push(body);
                        ("text/plain", String::new())
                    } else if line.starts_with("GET /poll") {
                        let command = page.command.lock().unwrap().take();
                        ("text/plain", command.unwrap_or("stay").to_owned())
                    } else if line.starts_with("GET /other") {
                        (
                            "text/html",
                            "<title>Other</title><p>Elsewhere</p>".to_owned(),
                        )
                    } else {
                        ("text/html", LOGIN_PAGE.to_owned())
                    };
                    let reply = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(reply.as_bytes()).await;
                });
            }
        });
        // A name with a registrable domain: the service refuses a bare IP.
        format!("http://fill.localhost:{port}")
    }
}

type ShellWindow = WindowHandle<Root>;

struct Env {
    window: ShellWindow,
    shell: Entity<Shell>,
    endpoint: Endpoint,
    tab: Tab,
    workspace: String,
    page: Page,
    base: String,
    store: LoginStore,
}

/// Polls until `read` has something, or panics naming `what`.
async fn until<T>(
    cx: &mut AsyncApp,
    what: &str,
    mut read: impl FnMut(&mut AsyncApp) -> Option<T>,
) -> T {
    for _ in 0..800 {
        if let Some(found) = read(cx) {
            return found;
        }
        cx.background_executor()
            .timer(Duration::from_millis(25))
            .await;
    }
    panic!("timed out waiting for {what}");
}

fn unique() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("clast-browser fill check {} {nanos}", std::process::id())
}

fn login(base: &str, username: &str) -> Login {
    Login {
        site: Site::parse(base).unwrap(),
        username: username.into(),
    }
}

fn ref_of(snapshot: &str, name: &str) -> String {
    snapshot
        .lines()
        .find(|line| line.contains(&format!("\"{name}\"")) && line.contains("[ref="))
        .and_then(|line| line.split("[ref=").nth(1)?.split(']').next())
        .unwrap_or_else(|| panic!("no {name} in the snapshot: {snapshot}"))
        .to_owned()
}

fn leaks(text: &str) -> Option<&'static str> {
    ALL.into_iter().find(|password| text.contains(password))
}

/// An agent joins the window, which the person allows, and gets a client on
/// the grant's token.
async fn join(
    cx: &mut AsyncApp,
    runtime: &tokio::runtime::Handle,
    env: &Env,
    name: &'static str,
) -> String {
    let (socket, workspace) = (env.endpoint.socket.clone(), env.workspace.clone());
    let asking = runtime.spawn(async move {
        let mut pairing = Client::pair(&socket).await.unwrap();
        pairing
            .request_join_from(&workspace, name, Some("/work/app"))
            .await
            .unwrap()
    });
    until(cx, "the join prompt", |cx| {
        cx.update(|cx| env.shell.read(cx).join_request())
    })
    .await;
    env.shell
        .update(cx, |shell, cx| shell.answer_join(true, cx));
    asking.await.unwrap().token
}

/// The agent's snapshot of the page and the ref of its password field,
/// after navigating to `path`.
async fn open_login(
    runtime: &tokio::runtime::Handle,
    env: &Env,
    token: &str,
    path: &str,
) -> (String, String) {
    let (socket, token, tab) = (
        env.endpoint.socket.clone(),
        token.to_owned(),
        env.tab.clone(),
    );
    let url = format!("{}{path}", env.base);
    runtime
        .spawn(async move {
            let mut agent = Client::connect(&socket, &token).await.unwrap();
            agent.navigate(&tab, &url).await.unwrap();
            let text = agent.snapshot(&tab).await.unwrap().content.text;
            let field = ref_of(&text, "Password");
            (text, field)
        })
        .await
        .unwrap()
}

type Fill = tokio::task::JoinHandle<clast_browser_sdk::Result<clast_browser_sdk::LoginFill>>;

fn start_fill(runtime: &tokio::runtime::Handle, env: &Env, token: &str, field: &str) -> Fill {
    let (socket, token, tab, field) = (
        env.endpoint.socket.clone(),
        token.to_owned(),
        env.tab.clone(),
        field.to_owned(),
    );
    runtime.spawn(async move {
        let mut agent = Client::connect(&socket, &token).await?;
        agent.fill_login(&tab, &field).await
    })
}

async fn prompt(cx: &mut AsyncApp, env: &Env, fill: &Fill) -> clast_browser_shell::LoginFillPrompt {
    until(cx, "the login fill prompt", |cx| {
        assert!(!fill.is_finished(), "the fill was answered unasked");
        cx.read_entity(&env.shell, |shell, _| shell.login_fill_request())
    })
    .await
}

async fn snapshot(runtime: &tokio::runtime::Handle, env: &Env, token: &str) -> String {
    let (socket, token, tab) = (
        env.endpoint.socket.clone(),
        token.to_owned(),
        env.tab.clone(),
    );
    runtime
        .spawn(async move {
            let mut agent = Client::connect(&socket, &token).await.unwrap();
            agent.snapshot(&tab).await.unwrap().content.text
        })
        .await
        .unwrap()
}

/// A fixture password the page received.
async fn page_received(cx: &mut AsyncApp, env: &Env, entry: &str) {
    until(cx, "the page to receive the password", |_| {
        env.page
            .seen()
            .iter()
            .any(|seen| seen == entry)
            .then_some(())
    })
    .await;
}

/// The agent fills the one saved login: the page gets it, and the reply, the
/// journal, the workspace's events and a snapshot do not hold it.
async fn fills_without_the_password_reaching_anyone(
    cx: &mut AsyncApp,
    runtime: &tokio::runtime::Handle,
    env: &Env,
) {
    let token = join(cx, runtime, env, "Fill agent").await;
    let events = Arc::new(Mutex::new(String::new()));
    let watching = {
        let (socket, token, events) = (env.endpoint.socket.clone(), token.clone(), events.clone());
        runtime.spawn(async move {
            let mut watch = Client::connect(&socket, &token)
                .await
                .unwrap()
                .subscribe()
                .await
                .unwrap();
            while let Ok(Some(event)) = watch.next().await {
                events.lock().unwrap().push_str(&format!("{event:?}\n"));
            }
        })
    };
    let (before, field) = open_login(runtime, env, &token, "/login").await;
    // An empty password field already reads as a secret.
    assert!(before.contains("\"[secret]\""), "{before}");

    let fill = start_fill(runtime, env, &token, &field);
    let shown = prompt(cx, env, &fill).await;
    assert_eq!(
        shown,
        clast_browser_shell::LoginFillPrompt {
            agent: "Fill agent".into(),
            site: "fill.localhost".into(),
            project: Some("/work/app".into()),
            usernames: vec!["ada".into()],
            approved: None,
        }
    );
    env.shell.update(cx, |shell, cx| {
        shell.answer_signin(Some(SigninScope::ThisTime), cx)
    });
    let filled = fill.await.unwrap().unwrap();
    assert_eq!(
        (
            filled.site.as_str(),
            filled.username.as_str(),
            filled.value.as_str()
        ),
        ("fill.localhost", "ada", "[secret]")
    );
    assert_eq!(leaks(&format!("{filled:?}")), None);

    page_received(cx, env, &format!("pw={ADA_PASSWORD}")).await;
    page_received(cx, env, "email=ada").await;
    let after = snapshot(runtime, env, &token).await;
    assert_eq!(
        leaks(&after),
        None,
        "the snapshot holds the password: {after}"
    );
    assert!(after.contains("\"[secret]\""), "{after}");

    // The page turns the field into text: the snapshot still hides it.
    env.page.tell("reveal");
    // The page polls every 50 ms.
    cx.background_executor()
        .timer(Duration::from_millis(500))
        .await;
    let text = snapshot(runtime, env, &token).await;
    assert_eq!(leaks(&text), None, "a revealed field holds the password");
    assert!(text.contains("\"[secret]\""), "{text}");

    let endpoint = env.endpoint.clone();
    let journal = runtime
        .spawn(async move {
            let mut owner = endpoint.journal().await.unwrap();
            let mut text = String::new();
            for day in owner.journal_list().await.unwrap() {
                let mut cursor = None;
                loop {
                    let (events, next) = owner.journal_show(&day.session, cursor).await.unwrap();
                    text.push_str(&format!("{events:?}"));
                    if next.is_none() {
                        break;
                    }
                    cursor = next;
                }
            }
            text
        })
        .await
        .unwrap();
    assert_eq!(leaks(&journal), None, "the journal holds the password");
    assert!(
        journal.contains("fill_login"),
        "the fill is journaled: {journal}"
    );
    watching.abort();
    let events = events.lock().unwrap().clone();
    assert!(!events.is_empty(), "the subscription saw nothing");
    assert_eq!(leaks(&events), None, "an event holds the password");
    println!("ok fills_without_the_password_reaching_anyone");
}

/// A page that navigates while the prompt is open gets nothing.
async fn a_navigation_while_asking_fills_nothing(
    cx: &mut AsyncApp,
    runtime: &tokio::runtime::Handle,
    env: &Env,
) {
    let token = join(cx, runtime, env, "Stale agent").await;
    let (_, field) = open_login(runtime, env, &token, "/login").await;
    let received = env.page.seen().len();
    let fill = start_fill(runtime, env, &token, &field);
    prompt(cx, env, &fill).await;
    let (socket, other, tab) = (env.endpoint.socket.clone(), token.clone(), env.tab.clone());
    let url = format!("{}/other", env.base);
    runtime
        .spawn(async move {
            let mut agent = Client::connect(&socket, &other).await.unwrap();
            agent.navigate(&tab, &url).await.unwrap();
        })
        .await
        .unwrap();
    env.shell.update(cx, |shell, cx| {
        shell.answer_signin(Some(SigninScope::ThisTime), cx)
    });
    let stale = fill.await.unwrap().unwrap_err();
    assert_eq!(stale.code(), Some(ErrorCode::StaleRef), "{stale}");
    cx.background_executor()
        .timer(Duration::from_millis(500))
        .await;
    assert_eq!(env.page.seen().len(), received, "{:?}", env.page.seen());
    println!("ok a_navigation_while_asking_fills_nothing");
}

/// A page that replaces the field without navigating gets nothing.
async fn a_replaced_field_while_asking_fills_nothing(
    cx: &mut AsyncApp,
    runtime: &tokio::runtime::Handle,
    env: &Env,
) {
    let token = join(cx, runtime, env, "Replace agent").await;
    let (_, field) = open_login(runtime, env, &token, "/login").await;
    let received = env.page.seen().len();
    let fill = start_fill(runtime, env, &token, &field);
    prompt(cx, env, &fill).await;
    env.page.tell("swap");
    // The page polls every 50 ms; the replacement is in before the answer.
    cx.background_executor()
        .timer(Duration::from_millis(600))
        .await;
    env.shell.update(cx, |shell, cx| {
        shell.answer_signin(Some(SigninScope::ThisTime), cx)
    });
    let stale = fill.await.unwrap().unwrap_err();
    assert_eq!(stale.code(), Some(ErrorCode::StaleRef), "{stale}");
    cx.background_executor()
        .timer(Duration::from_millis(500))
        .await;
    assert_eq!(env.page.seen().len(), received, "{:?}", env.page.seen());
    println!("ok a_replaced_field_while_asking_fills_nothing");
}

/// Several saved logins: the person picks one. An approval for the site
/// covers later fills, which still ask for the pick, without the scopes;
/// Manage Approved Agents lists it as a login fill and revokes it.
async fn several_logins_make_the_person_pick(
    cx: &mut AsyncApp,
    runtime: &tokio::runtime::Handle,
    env: &Env,
) {
    env.store
        .save(&login(&env.base, "grace"), GRACE_PASSWORD)
        .unwrap();
    let token = join(cx, runtime, env, "Pick agent").await;
    let (_, field) = open_login(runtime, env, &token, "/login").await;
    let fill = start_fill(runtime, env, &token, &field);
    let shown = prompt(cx, env, &fill).await;
    assert_eq!(shown.usernames, ["ada", "grace"]);
    assert_eq!(shown.approved, None);
    env.shell
        .update(cx, |shell, cx| shell.pick_fill_login("grace", cx));
    env.shell.update(cx, |shell, cx| {
        shell.answer_signin(Some(SigninScope::Site), cx)
    });
    let filled = fill.await.unwrap().unwrap();
    assert_eq!(filled.username, "grace");
    page_received(cx, env, &format!("pw={GRACE_PASSWORD}")).await;
    page_received(cx, env, "email=grace").await;

    // Covered by the site approval: it still asks which login, but not how
    // long.
    let (_, field) = open_login(runtime, env, &token, "/login").await;
    let fill = start_fill(runtime, env, &token, &field);
    let shown = prompt(cx, env, &fill).await;
    assert_eq!(shown.approved, Some(SigninScope::Site));
    env.shell
        .update(cx, |shell, cx| shell.pick_fill_login("ada", cx));
    env.shell.update(cx, |shell, cx| {
        shell.answer_signin(Some(SigninScope::ThisTime), cx)
    });
    assert_eq!(fill.await.unwrap().unwrap().username, "ada");
    // The page received ada's password again, after the first scenario.
    until(cx, "the second fill", |_| {
        let ada = format!("pw={ADA_PASSWORD}");
        (env.page.seen().iter().filter(|s| **s == ada).count() >= 2).then_some(())
    })
    .await;

    env.shell
        .update(cx, |shell, cx| shell.open_approved_agents(cx));
    let site_fill = |a: &clast_browser_sdk::SigninEntry| {
        a.kind == SigninKind::LoginFill && a.scope == SigninScope::Site
    };
    let approvals = until(cx, "the approvals", |cx| {
        cx.read_entity(&env.shell, |shell, _| shell.site_signins())
            .filter(|approvals| approvals.iter().any(site_fill))
    })
    .await;
    let entry = approvals.iter().find(|a| site_fill(a)).unwrap();
    assert_eq!(entry.site.as_deref(), Some("fill.localhost"));
    let approval = entry.approval.clone();
    env.shell
        .update(cx, |shell, cx| shell.revoke_site_signin(&approval, cx));
    until(cx, "the revoked approval to leave the list", |cx| {
        cx.read_entity(&env.shell, |shell, _| shell.site_signins())
            .filter(|approvals| !approvals.iter().any(site_fill))
    })
    .await;
    println!("ok several_logins_make_the_person_pick");
}

async fn run_all(cx: &mut AsyncApp, runtime: &tokio::runtime::Handle, endpoint: Endpoint) {
    let page = Page::default();
    let base = {
        let page = page.clone();
        runtime
            .spawn(async move { page.serve().await })
            .await
            .unwrap()
    };
    let (window, shell): (ShellWindow, Entity<Shell>) = cx.update(|cx| {
        let window = open_shell(cx, runtime, Ok(endpoint.clone()), false);
        let shell = window
            .update(cx, |root, _, _| {
                root.view().clone().downcast().ok().unwrap()
            })
            .unwrap();
        (window, shell)
    });
    let (token, tab) = until(cx, "the window to connect", |cx| {
        cx.read_entity(&shell, |shell, _| {
            Some((
                shell.workspace_token()?.to_owned(),
                shell.frame().active()?.tab.clone(),
            ))
        })
    })
    .await;
    // The profile host registers with the window; its host connection then
    // declares `fill_login`.
    until(cx, "the window to use the profile", |cx| {
        cx.read_entity(&shell, |shell, _| shell.profile_store())
    })
    .await;
    let workspace = {
        let socket = endpoint.socket.clone();
        let client = runtime
            .spawn(async move { Client::connect(socket, &token).await.unwrap() })
            .await
            .unwrap();
        let Role::Workspace { workspace } = client.role().clone() else {
            panic!("the window's token reaches its workspace");
        };
        workspace
    };
    let store = LoginStore::marked(&unique());
    shell.update(cx, |shell, _| shell.use_login_store(store.clone()));
    store.save(&login(&base, "ada"), ADA_PASSWORD).unwrap();
    let env = Env {
        window,
        shell,
        endpoint,
        tab,
        workspace,
        page,
        base,
        store,
    };
    let _ = env.window;
    let result = {
        let mut test = std::pin::pin!(async {
            fills_without_the_password_reaching_anyone(cx, runtime, &env).await;
            a_navigation_while_asking_fills_nothing(cx, runtime, &env).await;
            a_replaced_field_while_asking_fills_nothing(cx, runtime, &env).await;
            several_logins_make_the_person_pick(cx, runtime, &env).await;
        });
        std::future::poll_fn(|cx| {
            catch_unwind(AssertUnwindSafe(|| test.as_mut().poll(cx))).map_or_else(
                |panic| std::task::Poll::Ready(Err(panic)),
                |poll| poll.map(Ok),
            )
        })
        .await
    };
    for saved in env.store.list().unwrap_or_default() {
        let _ = env.store.delete(&saved);
    }
    if result.is_err() {
        std::process::exit(1);
    }
}

pub(crate) fn run() {
    if !objc2::available!(macos = 14.0) {
        println!("skipped login_fill (macOS 14 or later)");
        return;
    }
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let (daemon, endpoint) = runtime.block_on(crate::daemon::start());
    gpui_platform::application()
        .with_assets(clast_browser_shell::ShellAssets)
        .run(move |cx| {
            cx.spawn(async move |cx| {
                run_all(cx, runtime.handle(), endpoint).await;
                drop(daemon);
                println!("login_fill passed");
                cx.update(|cx| cx.quit());
            })
            .detach();
        });
}
