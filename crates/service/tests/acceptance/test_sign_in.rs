//! #619: a fixture login outlives its private test workspace. The fixture
//! shows the account only to the session cookie its login set and reads the
//! user's name from localStorage.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use clast_browser_sdk::{
    Client, Error, ErrorCode, SessionState, WorkspaceEngine, WorkspaceGrant, WorkspaceOptions,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::{Service, ref_of};

const SESSION: &str = "fixture-session-4711";
const DEVICE: &str = "fixture-device-0815";
const NAME: &str = "482913";

/// `/login` signs in, any other path is the protected page.
async fn login_site() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut request = [0; 8192];
                let read = stream.read(&mut request).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&request[..read]).into_owned();
                let (mut cookies, mut page) = (String::new(), "<h1>Please sign in</h1>".into());
                if request.starts_with("GET /login ") {
                    cookies = format!(
                        "set-cookie: sid={SESSION}; Path=/; HttpOnly; SameSite=Strict\r\n\
                         set-cookie: device={DEVICE}; Path=/; Max-Age=86400\r\n"
                    );
                    page = format!("<script>localStorage.setItem('name', '{NAME}')</script>");
                } else if request.contains(&format!("sid={SESSION}")) {
                    page = "<button></button><button id=device></button><p id=scripts></p><script>
                        document.querySelector('button').textContent =
                          'Account of ' + localStorage.getItem('name');
                        document.querySelector('#device').textContent =
                          'On ' + document.cookie;
                        document.querySelector('#scripts').textContent =
                          'Scripts see sid: ' + document.cookie.includes('sid=');
                        </script>"
                        .into();
                }
                let answer = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\n{cookies}content-length: {}\r\n\
                     connection: close\r\n\r\n{page}",
                    page.len()
                );
                let _ = stream.write_all(answer.as_bytes()).await;
            });
        }
    });
    origin
}

async fn owner(service: &Service) -> Client {
    let connected = Client::connect(&service.socket, &service.owner_token()).await;
    connected.unwrap()
}

async fn workspace(service: &Service, private: bool) -> (Client, WorkspaceGrant) {
    let mut options = WorkspaceOptions::new(WorkspaceEngine::Chromium);
    if private {
        options = options.private_test();
    }
    let made = owner(service).await.create_workspace_on(options).await;
    let grant = made.unwrap();
    let client = Client::connect(&service.socket, &grant.token).await;
    (client.unwrap(), grant)
}

/// The text of `url` in a new tab.
async fn page(ws: &mut Client, url: &str) -> String {
    let tab = ws.open_tab(Some(url)).await.unwrap();
    ws.snapshot(&tab).await.unwrap().content.text
}

fn files_with(dir: &Path, text: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let path = entry.path();
        // The service's lock, always empty: Windows refuses to read it.
        if path.ends_with("lock") {
            continue;
        }
        // Chromium's own profile holds what its pages store.
        if path.is_dir() && !path.ends_with("chromium-profiles") {
            found.extend(files_with(&path, text));
        } else if path.is_file()
            && String::from_utf8_lossy(&std::fs::read(&path).unwrap()).contains(text)
        {
            found.push(path);
        }
    }
    found
}

/// Clicks the buttons that show the stored name and a cookie, each alone: one
/// value hides all of a label. The journal keeps the clicks without either.
async fn click_account(
    ws: &mut Client,
    tab: &clast_browser_sdk::Tab,
    owner: &mut Client,
    grant: &WorkspaceGrant,
) {
    let shown = ws.snapshot(tab).await.unwrap().content.text;
    for label in [format!("Account of {NAME}"), format!("On device={DEVICE}")] {
        ws.click(tab, &ref_of(&shown, &label)).await.unwrap();
    }
    let journal = owner.automation().journal_show(&grant.workspace, None);
    let events = format!("{:?}", journal.await.unwrap().0);
    assert_eq!(events.matches("click").count(), 2, "{events}");
    for secret in [SESSION, DEVICE, NAME] {
        assert!(!events.contains(secret), "{events}");
    }
}

fn refusal<T: std::fmt::Debug>(result: Result<T, Error>) -> (Option<ErrorCode>, String) {
    let e = result.unwrap_err();
    (e.code(), e.to_string())
}

#[tokio::test]
async fn a_fixture_login_is_restored_after_its_workspace_ended() {
    let (service, origin) = (Service::start().await, login_site().await);
    let (mut source, grant) = workspace(&service, true).await;
    page(&mut source, &format!("{origin}/login")).await;
    let saved = source.automation().save_test_sign_in([&origin]).await;
    let saved = saved.unwrap();
    assert_eq!((saved.cookies, saved.local_storage), (2, 1));
    assert_eq!(saved.origins, std::slice::from_ref(&origin));

    let mut owner = owner(&service).await;
    let tab = source.open_tab(Some(&origin)).await.unwrap();
    click_account(&mut source, &tab, &mut owner, &grant).await;
    drop(source);
    owner.browser().end_session(&grant.workspace).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    let ended = async |owner: &mut Client| {
        let sessions = owner.browser().list_sessions().await.unwrap();
        let source = sessions.iter().find(|s| s.id == grant.workspace);
        source.is_none_or(|s| s.state != SessionState::Ending)
    };
    while !ended(&mut owner).await {
        assert!(Instant::now() < deadline, "the source did not end");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    let (mut restored, grant) = workspace(&service, true).await;
    let (mut control, _) = workspace(&service, true).await;
    let back = restored
        .automation()
        .restore_test_sign_in(&saved.id.0)
        .await;
    assert_eq!(back.unwrap(), saved);
    let tab = restored.open_tab(Some(&origin)).await.unwrap();
    let first = restored.snapshot(&tab).await.unwrap().content.text;
    assert!(first.contains(&format!("Account of {NAME}")), "{first}");
    assert!(first.contains("Scripts see sid: false"), "{first}");
    let clean = page(&mut control, &origin).await;
    assert!(clean.contains("Please sign in"), "{clean}");

    click_account(&mut restored, &tab, &mut owner, &grant).await;
    // Only the saved file holds a value.
    let state = service.state.path().join("state");
    let file = state.join(format!("test-sign-ins/{}.json", saved.id.0));
    for secret in [SESSION, DEVICE] {
        assert_eq!(files_with(&state, secret), std::slice::from_ref(&file));
    }
    assert!(files_with(&state, &saved.id.0).is_empty());

    // Deleted: the workspace that has it stays signed in, no other gets it.
    let deleted = control.automation().delete_test_sign_in(&saved.id.0).await;
    deleted.unwrap();
    assert!(!file.exists());
    assert!(page(&mut restored, &origin).await.contains("Account of"));
    let (mut late, _) = workspace(&service, true).await;
    let (code, _) = refusal(late.automation().restore_test_sign_in(&saved.id.0).await);
    assert_eq!(code, Some(ErrorCode::UnknownSignin));
}

#[tokio::test]
async fn a_refused_sign_in_leaves_the_workspace_as_it_was() {
    let (service, origin) = (Service::start().await, login_site().await);
    let (mut source, _) = workspace(&service, true).await;
    let (code, _) = refusal(source.automation().save_test_sign_in([&origin]).await);
    assert_eq!(code, Some(ErrorCode::NothingToCopy));
    page(&mut source, &format!("{origin}/login")).await;
    let saved = source.automation().save_test_sign_in([&origin]).await;
    let id = saved.unwrap().id.0;

    // Only private test workspaces take part.
    let (mut ordinary, _) = workspace(&service, false).await;
    for (code, _) in [
        refusal(ordinary.automation().save_test_sign_in([&origin]).await),
        refusal(ordinary.automation().restore_test_sign_in(&id).await),
        refusal(ordinary.automation().delete_test_sign_in(&id).await),
    ] {
        assert_eq!(code, Some(ErrorCode::Forbidden));
    }

    let (mut target, _) = workspace(&service, true).await;
    let path = format!("state/test-sign-ins/{id}.json");
    let path = service.state.path().join(path);
    let good = std::fs::read_to_string(&path).unwrap();
    for (changed, why) in [
        (good.replace("4711", "4712"), "damaged"),
        (
            good.replacen("\"version\":1", "\"version\":9", 1),
            "version",
        ),
        (
            good.replacen("chromium", "firefox", 1),
            "another browser engine",
        ),
    ] {
        std::fs::write(&path, changed).unwrap();
        let (code, said) = refusal(target.automation().restore_test_sign_in(&id).await);
        assert_eq!(code, Some(ErrorCode::BadRequest), "{said}");
        assert!(said.contains(why) && !said.contains("fixture-"), "{said}");
    }
    std::fs::write(&path, good).unwrap();
    let shown = page(&mut target, &origin).await;
    assert!(shown.contains("Please sign in"), "{shown}");

    // It has a tab now, and stays signed out.
    let (code, said) = refusal(target.automation().restore_test_sign_in(&id).await);
    assert_eq!(code, Some(ErrorCode::BadRequest), "{said}");
    assert!(said.contains("had a tab"), "{said}");
    let shown = page(&mut target, &origin).await;
    assert!(shown.contains("Please sign in"), "{shown}");
}

/// The browser may sleep once no call runs. A restore whose client hung up
/// still counts as one, so it is whole when the workspace is used again.
#[tokio::test]
async fn a_client_that_hangs_up_leaves_a_whole_sign_in() {
    hang_up_midway(false).await;
}

#[tokio::test]
async fn a_save_during_a_restore_gets_all_of_it() {
    hang_up_midway(true).await;
}

async fn hang_up_midway(meet: bool) {
    let sleepy = Service::launch(|cmd| {
        cmd.args(["--engine-sleep-after", "1s"]);
    });
    let service = sleepy.await;
    let (mut source, _) = workspace(&service, true).await;
    let mut origins = Vec::new();
    for _ in 0..16 {
        let origin = login_site().await;
        let tab = source.open_tab(Some(&format!("{origin}/login"))).await;
        source.close_tab(&tab.unwrap()).await.unwrap();
        origins.push(origin);
    }
    let saved = source.automation().save_test_sign_in(&origins).await;
    let saved = saved.unwrap();
    assert_eq!((saved.cookies, saved.local_storage), (2, 16));

    let (mut target, grant) = workspace(&service, true).await;
    // Its context is there already, so the hang-up comes while it writes.
    let (code, _) = refusal(target.automation().save_test_sign_in(&origins).await);
    assert_eq!(code, Some(ErrorCode::NothingToCopy));
    let mut other = Client::connect(&service.socket, &grant.token)
        .await
        .unwrap();
    let restore = target.automation().restore_test_sign_in(&saved.id.0);
    let hung_up = tokio::time::timeout(Duration::from_millis(300), restore).await;
    assert!(hung_up.is_err(), "the restore was over before the hang-up");
    drop(target);
    if meet {
        let met = other
            .automation()
            .save_test_sign_in(&origins)
            .await
            .unwrap();
        assert_eq!((met.cookies, met.local_storage), (2, 16));
        return;
    }
    drop(other);
    // Without a call that would keep the browser awake.
    let deadline = Instant::now() + Duration::from_secs(60);
    while !service.browsers().is_empty() {
        assert!(Instant::now() < deadline, "the idle browser never slept");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    let mut target = Client::connect(&service.socket, &grant.token)
        .await
        .unwrap();
    let held = target.automation().save_test_sign_in(&origins).await;
    let held = held.unwrap();
    assert_eq!((held.cookies, held.local_storage), (2, 16));
}
