//! An agent joined to a profile window fills a saved login (#107). The
//! window prompts as the profile host; the Keychain item stays in a test
//! security domain. The password reaches the page and nowhere else: not the
//! fill's reply, the session journal, the workspace's events or a snapshot.
//! A page that navigates, or replaces the field, while the prompt is open is
//! left alone. An identifier-first sign-in fills the username on one page and
//! the password of the same login on the next, with one prompt.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use clast_browser_sdk::{
    Client, Endpoint, ErrorCode, LoginField, Role, SigninKind, SigninScope, Tab,
};
use clast_browser_shell::logins::{Login, Site};
use clast_browser_shell::{LoginStore, Shell, open_shell};
use gpui::{AppContext as _, AsyncApp, Entity, WindowHandle};
use gpui_component::Root;
use objc2_app_kit::{NSFloatingWindowLevel, NSView};
use raw_window_handle::{HasWindowHandle as _, RawWindowHandle};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

const ADA_PASSWORD: &str = "ada-fixture-password-7c41";
const GRACE_PASSWORD: &str = "grace-fixture-password-e9d2";
const LINUS_PASSWORD: &str = "linus-fixture-password-3b8a";
const ALL: [&str; 3] = [ADA_PASSWORD, GRACE_PASSWORD, LINUS_PASSWORD];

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

/// The first step of an identifier-first sign-in: only the username, then
/// the page moves on to the password page.
const ID_PAGE: &str = r#"<title>Sign in</title>
<form onsubmit="return false">
  <label>Email <input id="email" name="email" type="email" autocomplete="username"></label>
</form>
<script>
  document.getElementById('email').addEventListener('change', async (event) => {
    await fetch('/seen', { method: 'POST', body: 'email=' + event.target.value });
    location.href = '/pw';
  });
</script>"#;

/// A page with a search box and nothing else: no username field.
const SEARCH_PAGE: &str = r#"<title>Search</title>
<input type="text" name="q" aria-label="Search">"#;

/// The second step: only the password field.
const PW_PAGE: &str = r#"<title>Password</title>
<form onsubmit="return false">
  <label>Password <input id="pw" type="password" name="pw"></label>
</form>
<script>
  document.getElementById('pw').addEventListener('change', (event) =>
    fetch('/seen', { method: 'POST', body: 'pw=' + event.target.value }));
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
                    } else if line.starts_with("GET /id") {
                        ("text/html", ID_PAGE.to_owned())
                    } else if line.starts_with("GET /search") {
                        ("text/html", SEARCH_PAGE.to_owned())
                    } else if line.starts_with("GET /pw") {
                        ("text/html", PW_PAGE.to_owned())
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
        format!("http://localhost:{port}")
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

/// The ref of the field labelled `label` once the tab's page shows it, after
/// navigating to `path` when given.
async fn field_on_page(
    runtime: &tokio::runtime::Handle,
    env: &Env,
    token: &str,
    path: Option<&str>,
    label: &'static str,
) -> String {
    let (socket, token, tab) = (
        env.endpoint.socket.clone(),
        token.to_owned(),
        env.tab.clone(),
    );
    let url = path.map(|path| format!("{}{path}", env.base));
    runtime
        .spawn(async move {
            let mut agent = Client::connect(&socket, &token).await.unwrap();
            if let Some(url) = url {
                agent.navigate(&tab, &url).await.unwrap();
            }
            for _ in 0..200 {
                // The page may move on to the next one mid-snapshot, which
                // the engine answers with a retry.
                let text = match agent.snapshot(&tab).await {
                    Ok(snapshot) => snapshot.content.text,
                    Err(clast_browser_sdk::Error::Service(e)) if e.message.ends_with("; retry") => {
                        String::new()
                    }
                    Err(e) => panic!("snapshot: {e:?}"),
                };
                if text.contains(&format!("\"{label}\"")) {
                    return ref_of(&text, label);
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            panic!("the page never showed {label}");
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

/// Collects the workspace events the grant's connection sees, as text.
fn watch_events(
    runtime: &tokio::runtime::Handle,
    env: &Env,
    token: &str,
) -> (Arc<Mutex<String>>, tokio::task::JoinHandle<()>) {
    let events = Arc::new(Mutex::new(String::new()));
    let (socket, token, seen) = (
        env.endpoint.socket.clone(),
        token.to_owned(),
        events.clone(),
    );
    let watching = runtime.spawn(async move {
        let mut watch = Client::connect(&socket, &token)
            .await
            .unwrap()
            .subscribe()
            .await
            .unwrap();
        while let Ok(Some(event)) = watch.next().await {
            seen.lock().unwrap().push_str(&format!("{event:?}\n"));
        }
    });
    (events, watching)
}

/// Every session journal event, as text.
async fn journal_text(runtime: &tokio::runtime::Handle, env: &Env) -> String {
    let endpoint = env.endpoint.clone();
    runtime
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
        .unwrap()
}

/// A fill an approval covers: it finishes with no prompt.
async fn fill_without_asking(
    cx: &mut AsyncApp,
    runtime: &tokio::runtime::Handle,
    env: &Env,
    token: &str,
    field: &str,
) -> clast_browser_sdk::LoginFill {
    let fill = start_fill(runtime, env, token, field);
    until(cx, "the covered fill", |cx| {
        let asked = cx.read_entity(&env.shell, |shell, _| shell.login_fill_request());
        assert_eq!(asked, None, "a covered fill asked again");
        fill.is_finished().then_some(())
    })
    .await;
    fill.await.unwrap().unwrap()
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
    let (events, watching) = watch_events(runtime, env, &token);
    let (before, field) = open_login(runtime, env, &token, "/login").await;
    // An empty password field already reads as a secret.
    assert!(before.contains("\"[secret]\""), "{before}");

    let fill = start_fill(runtime, env, &token, &field);
    let shown = prompt(cx, env, &fill).await;
    assert_eq!(
        shown,
        clast_browser_shell::LoginFillPrompt {
            agent: "Fill agent".into(),
            site: "localhost".into(),
            project: Some("/work/app".into()),
            usernames: vec!["ada".into()],
            approved: None,
            field: LoginField::Password,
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
        ("localhost", "ada", "[secret]")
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

    let journal = journal_text(runtime, env).await;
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
/// remembers the pick, so later fills ask nothing; Manage Approved Agents lists it as a login fill and revokes it.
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

    // Covered by the site approval, which remembers the pick: no prompt, the
    // same login.
    let (_, field) = open_login(runtime, env, &token, "/login").await;
    let again = fill_without_asking(cx, runtime, env, &token, &field).await;
    assert_eq!(again.username, "grace");
    assert_eq!(
        cx.read_entity(&env.shell, |shell, _| shell.login_fill_request()),
        None
    );
    until(cx, "the second fill", |_| {
        let grace = format!("pw={GRACE_PASSWORD}");
        (env.page.seen().iter().filter(|s| **s == grace).count() >= 2).then_some(())
    })
    .await;

    // The remembered login is deleted and another saved: the covered fill
    // asks for a pick again, still under the site approval.
    env.store.delete(&login(&env.base, "grace")).unwrap();
    env.store
        .save(&login(&env.base, "linus"), LINUS_PASSWORD)
        .unwrap();
    let (_, field) = open_login(runtime, env, &token, "/login").await;
    let fill = start_fill(runtime, env, &token, &field);
    let shown = prompt(cx, env, &fill).await;
    assert_eq!(shown.approved, Some(SigninScope::Site));
    assert_eq!(shown.usernames, ["ada", "linus"]);
    env.shell
        .update(cx, |shell, cx| shell.pick_fill_login("linus", cx));
    env.shell.update(cx, |shell, cx| {
        shell.answer_signin(Some(SigninScope::Site), cx)
    });
    assert_eq!(fill.await.unwrap().unwrap().username, "linus");
    page_received(cx, env, &format!("pw={LINUS_PASSWORD}")).await;
    env.store.delete(&login(&env.base, "linus")).unwrap();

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
    assert_eq!(entry.site.as_deref(), Some("localhost"));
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

/// An identifier-first sign-in: the username page asks once with several
/// saved logins; its page then moves on, and the password page fills the
/// same login with no prompt. The password reaches the page only, and only
/// on step 2.
async fn an_identifier_first_sign_in_fills_one_login_on_both_pages(
    cx: &mut AsyncApp,
    runtime: &tokio::runtime::Handle,
    env: &Env,
) {
    env.store
        .save(&login(&env.base, "grace"), GRACE_PASSWORD)
        .unwrap();
    let token = join(cx, runtime, env, "Identifier agent").await;
    let (events, watching) = watch_events(runtime, env, &token);

    // A search box is no username field: refused, with no prompt.
    let search = field_on_page(runtime, env, &token, Some("/search"), "Search").await;
    let refused = start_fill(runtime, env, &token, &search)
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(
        refused.code(),
        Some(ErrorCode::NotInteractable),
        "{refused}"
    );
    assert_eq!(
        cx.read_entity(&env.shell, |shell, _| shell.login_fill_request()),
        None
    );

    let email = field_on_page(runtime, env, &token, Some("/id"), "Email").await;
    let received = env.page.seen().len();

    let fill = start_fill(runtime, env, &token, &email);
    let shown = prompt(cx, env, &fill).await;
    assert_eq!(shown.usernames, ["ada", "grace"]);
    assert_eq!(shown.field, LoginField::Username);
    env.shell
        .update(cx, |shell, cx| shell.pick_fill_login("grace", cx));
    env.shell.update(cx, |shell, cx| {
        shell.answer_signin(Some(SigninScope::ThisTime), cx)
    });
    let first = fill.await.unwrap().unwrap();
    assert_eq!(
        (first.field, first.username.as_str(), first.value.as_str()),
        (LoginField::Username, "grace", "grace")
    );
    until(cx, "the page to receive the username", |_| {
        (env.page.seen().len() > received).then_some(())
    })
    .await;
    assert_eq!(env.page.seen()[received..], ["email=grace"]);

    // The page navigated to its password page.
    let field = field_on_page(runtime, env, &token, None, "Password").await;
    let second = fill_without_asking(cx, runtime, env, &token, &field).await;
    assert_eq!(
        (
            second.field,
            second.username.as_str(),
            second.value.as_str()
        ),
        (LoginField::Password, "grace", "[secret]")
    );
    assert_eq!(
        cx.read_entity(&env.shell, |shell, _| shell.login_fill_request()),
        None
    );
    until(cx, "the page to receive the password", |_| {
        (env.page.seen().len() > received + 1).then_some(())
    })
    .await;
    let seen = env.page.seen();
    assert_eq!(
        seen[received..],
        ["email=grace", &format!("pw={GRACE_PASSWORD}")]
    );
    assert_eq!(leaks(&format!("{first:?}{second:?}")), None);
    let after = snapshot(runtime, env, &token).await;
    assert_eq!(
        leaks(&after),
        None,
        "the snapshot holds a password: {after}"
    );
    let journal = journal_text(runtime, env).await;
    assert_eq!(leaks(&journal), None, "the journal holds a password");
    // Let the events of both fills arrive before reading them.
    cx.background_executor()
        .timer(Duration::from_millis(300))
        .await;
    watching.abort();
    let events = events.lock().unwrap().clone();
    assert_eq!(leaks(&events), None, "an event holds a password");
    println!("ok an_identifier_first_sign_in_fills_one_login_on_both_pages");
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
        // An occluded GPUI window does not draw the frame that mounts
        // WebKit, and the active app can raise its windows over this
        // inactive one at any time: keep it above normal windows (#160).
        window
            .update(cx, |_, window, _| {
                let RawWindowHandle::AppKit(handle) = window.window_handle().unwrap().as_raw()
                else {
                    panic!("the native harness needs an AppKit window");
                };
                // SAFETY: GPUI keeps its AppKit view alive while the window is open.
                let view = unsafe { handle.ns_view.cast::<NSView>().as_ref() };
                let native = view.window().unwrap();
                native.setLevel(NSFloatingWindowLevel);
                native.orderFrontRegardless();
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
            an_identifier_first_sign_in_fills_one_login_on_both_pages(cx, runtime, &env).await;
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
