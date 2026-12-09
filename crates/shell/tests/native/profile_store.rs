//! #94: the person's windows share one persistent profile store. Two shell
//! windows against a real clast-browserd see each other's cookies; ending
//! an agent's WebKit workspace, which has a store of its own, leaves them in
//! place; and a window opened afterwards still has them.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use clast_browser_import::{Browser, KeySource};
use clast_browser_sdk::{Client, Endpoint, Tab};
use clast_browser_shell::logins::{Login, Site};
use clast_browser_shell::{LoginStore, Shell, open_shell};
use gpui::{AppContext as _, AsyncApp, Entity, OwnedMenuItem, WindowHandle};
use gpui_component::Root;
use objc2_app_kit::NSView;
use raw_window_handle::{HasWindowHandle as _, RawWindowHandle};
use rusqlite::Connection;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

type ShellWindow = WindowHandle<Root>;

/// Serves `/set/<name>`, which sets the persistent cookie `<name>=1`, and
/// every other path, which shows the cookies the request carried.
async fn cookie_server() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = vec![0; 4096];
            let n = stream.read(&mut request).await.unwrap_or(0);
            let request = String::from_utf8_lossy(&request[..n]).into_owned();
            let cookie = request
                .lines()
                .find_map(|l| l.strip_prefix("Cookie: "))
                .unwrap_or("none")
                .to_owned();
            let set = request
                .strip_prefix("GET /set/")
                .and_then(|rest| rest.split(' ').next())
                .map(|name| format!("Set-Cookie: {name}=1; Max-Age=3600; Path=/\r\n"))
                .unwrap_or_default();
            let body = format!("<title>Cookie</title><p>cookie {cookie}</p>");
            let reply = format!(
                "HTTP/1.1 200 OK\r\n{set}Content-Type: text/html\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(reply.as_bytes()).await;
        }
    });
    base
}

/// A shell window and the agent connection to its workspace.
struct Window {
    handle: ShellWindow,
    agent: Client,
    tab: Tab,
}

impl Window {
    async fn show(&mut self, url: &str) -> String {
        self.agent.navigate(&self.tab, url).await.unwrap();
        self.agent.snapshot(&self.tab).await.unwrap().content.text
    }
}

async fn open_window(
    cx: &mut AsyncApp,
    runtime: &tokio::runtime::Handle,
    endpoint: &Endpoint,
) -> Window {
    let (handle, shell): (ShellWindow, Entity<Shell>) = cx.update(|cx| {
        let handle = open_shell(cx, runtime, Ok(endpoint.clone()), false);
        let shell = handle
            .update(cx, |root, _, _| {
                root.view().clone().downcast().ok().unwrap()
            })
            .unwrap();
        (handle, shell)
    });
    let mut waited = 0;
    let (token, tab) = loop {
        let ready = cx.update(|cx| {
            let shell = shell.read(cx);
            Some((
                shell.workspace_token()?.to_owned(),
                shell.frame().active()?.tab.clone(),
            ))
        });
        if let Some(ready) = ready {
            break ready;
        }
        assert!(waited < 800, "the window never connected");
        waited += 1;
        cx.background_executor()
            .timer(Duration::from_millis(25))
            .await;
    };
    let socket = endpoint.socket.clone();
    let agent = runtime
        .spawn(async move { Client::connect(socket, &token).await.unwrap() })
        .await
        .unwrap();
    Window { handle, agent, tab }
}

/// Runs `step` on the runtime, so the main thread keeps pumping AppKit.
async fn on_runtime<T: Send + 'static>(
    runtime: &tokio::runtime::Handle,
    step: impl Future<Output = T> + Send + 'static,
) -> T {
    runtime.spawn(step).await.unwrap()
}

struct FixtureKey;

impl KeySource for FixtureKey {
    fn password(&self, browser: Browser) -> Result<Vec<u8>, String> {
        assert_eq!(browser, Browser::Chrome);
        Ok(b"fixture-safe-storage-password".to_vec())
    }
}

fn chrome_profile(support: &Path) -> Connection {
    let chrome = support.join("Google/Chrome");
    let network = chrome.join("Default/Network");
    std::fs::create_dir_all(&network).unwrap();
    std::fs::write(
        chrome.join("Local State"),
        r#"{"profile":{"info_cache":{"Default":{"name":"Personal"}}}}"#,
    )
    .unwrap();
    // Present before Settings discovers the profile, so Import passwords is
    // enabled; the password check fills it.
    std::fs::write(chrome.join("Default/Login Data"), []).unwrap();
    let db = Connection::open(network.join("Cookies")).unwrap();
    // v10 fixture values under FixtureKey. The partitioned row cannot be
    // represented by the destination cookie store.
    db.execute_batch(
        "CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT);
         INSERT INTO meta VALUES ('version', '23');
         CREATE TABLE cookies(host_key TEXT, name TEXT, value TEXT, encrypted_value BLOB,
           path TEXT, expires_utc INTEGER, is_secure INTEGER, is_httponly INTEGER,
           samesite INTEGER, is_persistent INTEGER, top_frame_site_key TEXT);
         INSERT INTO cookies VALUES
           ('127.0.0.1', 'imported', '', x'76313020cc5123b53bf0e1ef3e5a670885c979',
            '/', 0, 0, 1, 1, 0, ''),
           ('127.0.0.1', 'unspecified', 'fixture', x'', '/', 0, 0, 0, -1, 0, ''),
           ('127.0.0.1', 'partitioned', '', x'', '/', 0, 0, 0, 0, 0, 'https://example.test');",
    )
    .unwrap();
    let expires = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 3600;
    db.execute(
        "INSERT INTO cookies VALUES
           ('.example.test', 'persistent', 'fixture', x'', '/account', ?1, 1, 1, 0, 1, '')",
        [((expires + 11_644_473_600) * 1_000_000) as i64],
    )
    .unwrap();
    db
}

async fn capture_import(cx: &mut AsyncApp, window: ShellWindow, filename: &str) {
    let Some(dir) = std::env::var_os("CLAST_SHELL_CAPTURE_DIR") else {
        return;
    };
    let number = window
        .update(cx, |_, window, _| {
            let RawWindowHandle::AppKit(handle) = window.window_handle().unwrap().as_raw() else {
                panic!("the native harness needs an AppKit window");
            };
            // SAFETY: GPUI owns the live AppKit view for this window borrow.
            let view = unsafe { handle.ns_view.cast::<NSView>().as_ref() };
            let native = view.window().unwrap();
            native.orderFrontRegardless();
            native.windowNumber()
        })
        .unwrap();
    cx.background_executor()
        .timer(Duration::from_millis(500))
        .await;
    let path = PathBuf::from(dir).join(filename);
    let status = std::process::Command::new("screencapture")
        .args(["-x", "-o", "-l", &number.to_string()])
        .arg(path)
        .status()
        .unwrap();
    assert!(status.success(), "screencapture {filename}: {status}");
}

async fn import_from_settings(cx: &mut AsyncApp, shell: &Entity<Shell>) {
    shell.update(cx, |shell, cx| shell.start_cookie_import(cx));
    for _ in 0..800 {
        if let Some(result) =
            cx.read_entity(shell, |shell, _| shell.cookie_import_result().cloned())
        {
            assert_eq!(
                result.unwrap(),
                "Google Chrome · Personal: Imported 3. Skipped 1 (1 partitioned)."
            );
            return;
        }
        cx.background_executor()
            .timer(Duration::from_millis(25))
            .await;
    }
    panic!("timed out waiting for the cookie import result");
}

async fn imports_cookies_into_the_profile(
    cx: &mut AsyncApp,
    runtime: &tokio::runtime::Handle,
    mut window: Window,
    base: &str,
) -> Window {
    let support = tempfile::tempdir().unwrap();
    let db = chrome_profile(support.path());
    let shell: Entity<Shell> = window
        .handle
        .update(cx, |root, window, cx| {
            let shell: Entity<Shell> = root.view().clone().downcast().ok().unwrap();
            shell.update(cx, |shell, cx| {
                shell.show_cookie_import_fixture(support.path(), Arc::new(FixtureKey), window, cx);
            });
            shell
        })
        .unwrap();
    import_from_settings(cx, &shell).await;
    capture_import(cx, window.handle, "settings-import.png").await;

    let read = format!("{base}/read?import=1");
    let (win, text) = on_runtime(runtime, async move {
        let text = window.show(&read).await;
        (window, text)
    })
    .await;
    window = win;
    assert!(
        text.contains("imported=first"),
        "the page sees the imported cookie: {text}"
    );
    assert!(
        text.contains("unspecified=fixture"),
        "the page sees the default SameSite cookie: {text}"
    );
    assert!(
        !text.contains("partitioned="),
        "the page does not see the skipped cookie: {text}"
    );

    db.execute(
        "UPDATE cookies SET encrypted_value = x'763130f8d48c068dda56e45d4563efd01a232a'
         WHERE name = 'imported'",
        [],
    )
    .unwrap();
    import_from_settings(cx, &shell).await;
    let read = format!("{base}/read?import=2");
    let (window, text) = on_runtime(runtime, async move {
        let text = window.show(&read).await;
        (window, text)
    })
    .await;
    assert!(
        text.contains("imported=updated"),
        "re-import replaces the value: {text}"
    );
    assert_eq!(
        text.matches("imported=").count(),
        1,
        "the page sees one cookie: {text}"
    );
    println!("ok imports_cookies_into_the_profile");
    imports_passwords_into_keychain(cx, window.handle, &shell, support.path()).await;
    window
}

async fn import_passwords(cx: &mut AsyncApp, shell: &Entity<Shell>) -> String {
    shell.update(cx, |shell, cx| shell.start_password_import(cx));
    for _ in 0..800 {
        let result = cx.read_entity(shell, |shell, _| shell.password_import_result().cloned());
        if let Some(result) = result {
            return result.unwrap();
        }
        cx.background_executor()
            .timer(Duration::from_millis(25))
            .await;
    }
    panic!("timed out waiting for the password import result");
}

/// #103: Settings imports the profile's saved logins into the Keychain
/// store. A login edited here after the source's last change survives a
/// re-import; a later change in the source replaces it.
async fn imports_passwords_into_keychain(
    cx: &mut AsyncApp,
    window: ShellWindow,
    shell: &Entity<Shell>,
    support: &Path,
) {
    let db = Connection::open(support.join("Google/Chrome/Default/Login Data")).unwrap();
    // v10 fixture passwords under FixtureKey: `chrome-ada`, `chrome-ada-newer`.
    db.execute_batch(
        "CREATE TABLE logins(origin_url VARCHAR NOT NULL, action_url VARCHAR,
           username_element VARCHAR, username_value VARCHAR, password_element VARCHAR,
           password_value BLOB, signon_realm VARCHAR NOT NULL, date_created INTEGER NOT NULL,
           blacklisted_by_user INTEGER NOT NULL, date_password_modified INTEGER NOT NULL DEFAULT 0);
         INSERT INTO logins VALUES
           ('https://shop.clast.test/login', '', 'u', 'ada', 'p',
            x'763130528b472cabea7a542dce92e47d940342', 'https://shop.clast.test/',
            13300000000000000, 0, 13300000000000000),
           ('android://hash@com.clast.app/', '', 'u', 'ada', 'p',
            x'763130528b472cabea7a542dce92e47d940342', 'android://hash@com.clast.app/',
            13300000000000000, 0, 0),
           ('https://never.clast.test/', '', 'u', '', 'p', x'', 'https://never.clast.test/',
            13300000000000000, 1, 0);",
    )
    .unwrap();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let store = LoginStore::marked(&format!("clast-browser check {nanos} import"));
    shell.update(cx, |shell, _| shell.use_login_store(store.clone()));
    let ada = Login {
        site: Site::parse("https://shop.clast.test").unwrap(),
        username: "ada".into(),
    };
    let skipped = "Skipped 2 (1 never saved, 1 not a website).";
    assert_eq!(
        import_passwords(cx, shell).await,
        format!("Google Chrome · Personal: Imported 1. Kept 0. {skipped}")
    );
    assert_eq!(store.list().unwrap(), vec![ada.clone()]);
    assert_eq!(store.password(&ada).unwrap(), "chrome-ada");
    capture_import(cx, window, "settings-import-passwords.png").await;

    // Edited here after the source's last change (2022): kept.
    store.change(&ada, "ada", Some("edited-here")).unwrap();
    assert_eq!(
        import_passwords(cx, shell).await,
        format!("Google Chrome · Personal: Imported 0. Kept 1. {skipped}")
    );
    assert_eq!(store.password(&ada).unwrap(), "edited-here");

    // Changed in the source after that edit: replaced.
    let later = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 3600;
    db.execute(
            "UPDATE logins SET date_password_modified = ?1,
               password_value = x'76313071dd060df1a8f18d81e5e93550b7cc8e8c4ab66fb466d3973cc69f222211729d'
             WHERE origin_url = 'https://shop.clast.test/login'",
            [((later + 11_644_473_600) * 1_000_000) as i64],
        )
        .unwrap();
    assert_eq!(
        import_passwords(cx, shell).await,
        format!("Google Chrome · Personal: Imported 1. Kept 0. {skipped}")
    );
    assert_eq!(store.password(&ada).unwrap(), "chrome-ada-newer");
    assert_eq!(store.list().unwrap().len(), 1);
    for login in store.list().unwrap_or_default() {
        let _ = store.delete(&login);
    }
    shell.update(cx, |shell, _| shell.use_login_store(LoginStore::shell()));
    println!("ok imports_passwords_into_keychain");
}

async fn imports_only_the_current_site_and_reloads(
    cx: &mut AsyncApp,
    runtime: &tokio::runtime::Handle,
    mut window: Window,
    base: &str,
) -> Window {
    let support = tempfile::tempdir().unwrap();
    let db = chrome_profile(support.path());
    db.execute(
        "INSERT INTO cookies VALUES
           ('localhost', 'unrelated', 'fixture', x'', '/', 0, 0, 0, 1, 0, '')",
        [],
    )
    .unwrap();
    let read = format!("{base}/read?site-import");
    let (mut window, text) = on_runtime(runtime, {
        let read = read.clone();
        async move {
            let text = window.show(&read).await;
            (window, text)
        }
    })
    .await;
    assert!(text.contains("cookie none"), "initially signed out: {text}");

    for attempt in 0..800 {
        let dispatched = window
            .handle
            .update(cx, |root, window, cx| {
                let shell: Entity<Shell> = root.view().clone().downcast().ok().unwrap();
                if !shell
                    .read(cx)
                    .frame()
                    .active()
                    .is_some_and(|tab| tab.url == read)
                {
                    return false;
                }
                let file = cx
                    .get_menus()
                    .unwrap()
                    .into_iter()
                    .find(|menu| menu.name == "File")
                    .unwrap();
                let Some(OwnedMenuItem::Action { name, action, .. }) =
                    file.items.into_iter().nth(2)
                else {
                    panic!("expected the import action after Close Tab");
                };
                assert_eq!(name, "Import This Site's Sign-in from Chrome");
                if !window.is_action_available(action.as_ref(), cx) {
                    return false;
                }
                shell.update(cx, |shell, _| {
                    shell.set_site_import_fixture(support.path().to_owned(), Arc::new(FixtureKey));
                });
                window.dispatch_action(action, cx);
                true
            })
            .unwrap();
        if dispatched {
            break;
        }
        assert!(
            attempt < 799,
            "the File menu import action never became available"
        );
        cx.background_executor()
            .timer(Duration::from_millis(25))
            .await;
    }

    // Observe the existing document without navigating. Only the action's
    // reload can make its HTTP response include the imported cookie.
    let port = base.rsplit_once(':').unwrap().1;
    let unrelated = format!("http://localhost:{port}/read");
    let mut window = on_runtime(runtime, async move {
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let text = window
                    .agent
                    .snapshot(&window.tab)
                    .await
                    .unwrap()
                    .content
                    .text;
                if text.contains("imported=first") {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("the File menu action did not reload the page signed in");
        window
    })
    .await;
    capture_import(cx, window.handle, "site-sign-in-import.png").await;

    let (window, text) = on_runtime(runtime, async move {
        let text = window.show(&unrelated).await;
        (window, text)
    })
    .await;
    assert!(text.contains("cookie none"), "unrelated host: {text}");
    println!("ok imports_only_the_current_site_and_reloads");
    window
}

async fn two_windows_share_a_profile_that_outlives_other_workspaces(
    cx: &mut AsyncApp,
    runtime: &tokio::runtime::Handle,
    endpoint: Endpoint,
    base: String,
) {
    let first = open_window(cx, runtime, &endpoint).await;
    let first = imports_only_the_current_site_and_reloads(cx, runtime, first, &base).await;
    let mut first = imports_cookies_into_the_profile(cx, runtime, first, &base).await;
    let mut second = open_window(cx, runtime, &endpoint).await;
    let (read, set_a, set_b) = (
        format!("{base}/read"),
        format!("{base}/set/a"),
        format!("{base}/set/b"),
    );

    // A cookie a page sets in either window shows in the other.
    let (mut first, mut second, text) = on_runtime(runtime, async move {
        first.show(&set_a).await;
        let text = second.show(&read).await;
        (first, second, text)
    })
    .await;
    assert!(
        text.contains("a=1"),
        "the second window sees the first's cookie: {text}"
    );
    let read = format!("{base}/read");
    let (mut first, second, text) = on_runtime(runtime, async move {
        second.show(&set_b).await;
        let text = first.show(&read).await;
        (first, second, text)
    })
    .await;
    assert!(
        text.contains("a=1") && text.contains("b=1"),
        "the first sees the second's: {text}"
    );

    // An agent's WebKit workspace has a store of its own; ending it removes
    // that store, not the profile's.
    let state_dir = endpoint.state_dir.clone().unwrap();
    let socket = endpoint.socket.clone();
    let read = format!("{base}/read");
    let _hidden = crate::hidden_app::EngineHost::new(endpoint.socket.with_extension("shell.sock"));
    let before = crate::hidden_app::stores();
    let (first, text) = on_runtime(runtime, async move {
        let owner = std::fs::read_to_string(state_dir.join("owner-token")).unwrap();
        let mut owner = Client::connect(&socket, owner.trim()).await.unwrap();
        let grant = owner.create_webkit_workspace().await.unwrap();
        let mut agent = Client::connect(&socket, &grant.token).await.unwrap();
        let tab = agent.open_tab(Some(&read)).await.unwrap();
        let agents = agent.snapshot(&tab).await.unwrap().content.text;
        let ours: Vec<_> = crate::hidden_app::stores()
            .difference(&before)
            .cloned()
            .collect();
        assert_eq!(ours.len(), 1, "one new store: {ours:?}");
        owner.end_session(&grant.workspace).await.unwrap();
        tokio::time::timeout(Duration::from_secs(60), async {
            while crate::hidden_app::stores().contains(&ours[0]) {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        })
        .await
        .expect("ending the workspace deleted its store");
        let text = first.show(&read).await;
        assert!(
            agents.contains("cookie none"),
            "the agent workspace starts signed out: {agents}"
        );
        (first, text)
    })
    .await;
    assert!(
        text.contains("a=1") && text.contains("b=1"),
        "the profile kept its cookies: {text}"
    );

    // A window opened after the others closed still has them.
    drop(second);
    first
        .handle
        .update(cx, |_, window, _| window.remove_window())
        .unwrap();
    drop(first);
    let mut reopened = open_window(cx, runtime, &endpoint).await;
    let read = format!("{base}/read");
    let (reopened, text) = on_runtime(runtime, async move {
        let text = reopened.show(&read).await;
        (reopened, text)
    })
    .await;
    assert!(
        text.contains("a=1") && text.contains("b=1"),
        "a reopened window has the profile's cookies: {text}"
    );
    a_profile_window_asks_before_an_agent_joins(cx, runtime, &endpoint, &reopened).await;
    a_profile_window_answers_site_sign_in_requests(cx, runtime, &endpoint, &reopened).await;
}

/// #105: this service auto-allows joins, yet a window on the profile asks,
/// and its prompt names the agent and the project it reported.
async fn a_profile_window_asks_before_an_agent_joins(
    cx: &mut AsyncApp,
    runtime: &tokio::runtime::Handle,
    endpoint: &Endpoint,
    window: &Window,
) {
    let clast_browser_sdk::Role::Workspace { workspace } = window.agent.role().clone() else {
        panic!("the window's token reaches its workspace");
    };
    let socket = endpoint.socket.clone();
    let asking = runtime.spawn(async move {
        let mut pairing = Client::pair(&socket).await.unwrap();
        pairing
            .request_join_from(&workspace, "Example MCP agent", Some("/work/app"))
            .await
    });
    let shell: Entity<Shell> = window
        .handle
        .update(cx, |root, _, _| {
            root.view().clone().downcast().ok().unwrap()
        })
        .unwrap();
    let mut waited = 0;
    let shown = loop {
        if let Some(shown) = cx.update(|cx| shell.read(cx).join_request()) {
            break shown;
        }
        assert!(!asking.is_finished(), "the join was granted without asking");
        assert!(waited < 800, "the join prompt never appeared");
        waited += 1;
        cx.background_executor()
            .timer(Duration::from_millis(25))
            .await;
    };
    assert_eq!(
        shown,
        ("Example MCP agent".to_owned(), Some("/work/app".to_owned()))
    );
    capture_import(cx, window.handle, "profile-join-prompt.png").await;
    assert!(
        !asking.is_finished(),
        "the prompt still waits for the person"
    );
    asking.abort();
    println!("ok a_profile_window_asks_before_an_agent_joins");
}

fn store_cookie(
    name: &str,
    domain: &str,
    expires: Option<SystemTime>,
) -> clast_browser_view::StoreCookie {
    clast_browser_view::StoreCookie {
        name: name.into(),
        value: format!("{name}-value"),
        domain: domain.into(),
        path: "/account".into(),
        expires,
        secure: true,
        http_only: true,
        same_site: Some(clast_browser_view::SameSite::Lax),
    }
}

/// Polls the window until `read` has something, or panics naming `what`.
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

/// An agent connection asks for the person's sign-in to `signin.test`.
fn ask_for_sign_in(
    runtime: &tokio::runtime::Handle,
    socket: &Path,
    token: &str,
    project: Option<&'static str>,
) -> tokio::task::JoinHandle<clast_browser_sdk::Result<clast_browser_sdk::SiteSignin>> {
    let (socket, token) = (socket.to_owned(), token.to_owned());
    runtime.spawn(async move {
        let mut agent = Client::connect(&socket, &token).await?;
        agent.request_site_signin("signin.test", project).await
    })
}

/// #161: the profile window prompts for an agent's site sign-in request and
/// exports only that site's cookies; an earlier approval answers the next
/// request with no prompt; revoking it in Manage Approved Agents ends it.
async fn a_profile_window_answers_site_sign_in_requests(
    cx: &mut AsyncApp,
    runtime: &tokio::runtime::Handle,
    endpoint: &Endpoint,
    window: &Window,
) {
    use clast_browser_sdk::{ErrorCode, SigninScope};

    let shell: Entity<Shell> = window
        .handle
        .update(cx, |root, _, _| {
            root.view().clone().downcast().ok().unwrap()
        })
        .unwrap();
    let store = cx
        .read_entity(&shell, |shell, _| shell.profile_store())
        .expect("the window uses the profile store");
    let later = SystemTime::now() + Duration::from_secs(3600);
    let seeded = vec![
        store_cookie("sid", ".signin.test", Some(later)),
        store_cookie("host", "www.signin.test", None),
        store_cookie("bare", "signin.test", None),
        store_cookie("other", ".other.test", Some(later)),
        store_cookie("lookalike", ".notsignin.test", Some(later)),
    ];
    let written = on_runtime(runtime, clast_browser_view::write_cookies(store, seeded)).await;
    assert_eq!(written.unwrap(), 5);

    // Only that registrable domain's cookies are exported, as they are.
    let mut exported = on_runtime(
        runtime,
        clast_browser_shell::export_site_cookies(store, "signin.test"),
    )
    .await
    .unwrap();
    exported.sort_by(|a, b| a.name.cmp(&b.name));
    let shapes: Vec<_> = exported
        .iter()
        .map(|c| (c.name.as_str(), c.domain.as_str(), c.expires.is_some()))
        .collect();
    assert_eq!(
        shapes,
        [
            ("bare", "signin.test", false),
            ("host", "www.signin.test", false),
            ("sid", ".signin.test", true),
        ]
    );
    let sid = &exported[2];
    assert_eq!(
        (
            sid.value.as_str(),
            sid.path.as_str(),
            sid.secure,
            sid.http_only
        ),
        ("sid-value", "/account", true, true)
    );
    assert_eq!(sid.same_site, Some(clast_browser_sdk::CookieSameSite::Lax));
    assert_eq!(
        sid.expires,
        Some(later.duration_since(UNIX_EPOCH).unwrap().as_secs() as i64)
    );

    // An agent in a headless workspace asks; the window prompts with the
    // workspace, the site and the project it reported.
    let state_dir = endpoint.state_dir.clone().unwrap();
    let socket = endpoint.socket.clone();
    let grant = on_runtime(runtime, async move {
        let owner = std::fs::read_to_string(state_dir.join("owner-token")).unwrap();
        let mut owner = Client::connect(&socket, owner.trim()).await.unwrap();
        owner.create_chromium_workspace().await.unwrap()
    })
    .await;
    let asking = ask_for_sign_in(runtime, &endpoint.socket, &grant.token, Some("/work/app"));
    let shown = until(cx, "the sign-in prompt", |cx| {
        assert!(!asking.is_finished(), "the request was answered unasked");
        cx.read_entity(&shell, |shell, _| shell.signin_request())
    })
    .await;
    assert_eq!(
        shown,
        (
            grant.workspace.clone(),
            "signin.test".to_owned(),
            Some("/work/app".to_owned())
        )
    );
    capture_import(cx, window.handle, "site-signin-prompt.png").await;
    shell.update(cx, |shell, cx| {
        shell.answer_signin(Some(SigninScope::Site), cx);
    });
    let copied = asking.await.unwrap().unwrap();
    assert_eq!((copied.scope, copied.copied), (SigninScope::Site, 3));
    assert!(copied.refused.is_empty(), "{:?}", copied.refused);

    // The approval covers the next request: no prompt.
    let again = ask_for_sign_in(runtime, &endpoint.socket, &grant.token, None);
    while !again.is_finished() {
        assert_eq!(
            cx.read_entity(&shell, |shell, _| shell.signin_request()),
            None,
            "a covered request asked again"
        );
        cx.background_executor()
            .timer(Duration::from_millis(25))
            .await;
    }
    assert_eq!(again.await.unwrap().unwrap().copied, 3);

    // Manage Approved Agents lists the approval and revokes it.
    shell.update(cx, |shell, cx| shell.open_approved_agents(cx));
    let approvals = until(cx, "the approvals", |cx| {
        cx.read_entity(&shell, |shell, _| shell.site_signins())
            .filter(|approvals| !approvals.is_empty())
    })
    .await;
    assert_eq!(approvals.len(), 1);
    assert_eq!(approvals[0].site.as_deref(), Some("signin.test"));
    assert_eq!(approvals[0].scope, SigninScope::Site);
    capture_import(cx, window.handle, "site-signin-approvals.png").await;
    let approval = approvals[0].approval.clone();
    shell.update(cx, |shell, cx| shell.revoke_site_signin(&approval, cx));
    until(cx, "the revoked approval to leave the list", |cx| {
        cx.read_entity(&shell, |shell, _| shell.site_signins())
            .filter(Vec::is_empty)
    })
    .await;

    // Revoked, the next request asks again, and a denial reaches the agent.
    let asking = ask_for_sign_in(runtime, &endpoint.socket, &grant.token, None);
    until(cx, "a prompt after the revoke", |cx| {
        cx.read_entity(&shell, |shell, _| shell.signin_request())
    })
    .await;
    shell.update(cx, |shell, cx| shell.answer_signin(None, cx));
    let denied = asking.await.unwrap().unwrap_err();
    assert_eq!(denied.code(), Some(ErrorCode::SigninDenied));
    println!("ok a_profile_window_answers_site_sign_in_requests");
}

pub(crate) fn run() {
    if !objc2::available!(macos = 14.0) {
        println!("skipped profile_store (macOS 14 or later)");
        return;
    }
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let (daemon, endpoint) = runtime.block_on(crate::daemon::start());
    let base = runtime.block_on(cookie_server());
    gpui_platform::application()
        .with_assets(clast_browser_shell::ShellAssets)
        .run(move |cx| {
            cx.spawn(async move |cx| {
                let result = {
                    let mut test =
                        std::pin::pin!(two_windows_share_a_profile_that_outlives_other_workspaces(
                            cx,
                            runtime.handle(),
                            endpoint,
                            base,
                        ));
                    std::future::poll_fn(|cx| {
                        catch_unwind(AssertUnwindSafe(|| test.as_mut().poll(cx))).map_or_else(
                            |panic| std::task::Poll::Ready(Err(panic)),
                            |poll| poll.map(Ok),
                        )
                    })
                    .await
                };
                drop(daemon);
                if result.is_err() {
                    std::process::exit(1);
                }
                println!("profile_store passed");
                cx.update(|cx| cx.quit());
            })
            .detach();
        });
}
