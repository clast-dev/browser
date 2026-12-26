//! `fill-login TAB REF` asks the profile host to fill the person's saved
//! login into a password field of a window the agent joined, and prints
//! who and where, never the password; any other token is told why not.

use clast_browser_engine_fake::{FakeLogins, LoginEngine};
use clast_browser_sdk::{Client, Event, JoinScope, ProfileHost, SigninScope};
use clast_browser_service::Service;

const PASSWORD: &str = "cli-password-7d41";

/// Runs the CLI in the workspace `token` names: exit code, stdout, stderr.
async fn run(socket: &std::path::Path, token: &str, args: &[&str]) -> (i32, String, String) {
    let out = tokio::process::Command::new(env!("CARGO_BIN_EXE_clast-browser"))
        .args(args)
        .env_clear()
        .env("CLAST_BROWSER_SOCKET", socket)
        .env("CLAST_BROWSER_TOKEN", token)
        .output()
        .await
        .unwrap();
    (
        out.status.code().unwrap(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[tokio::test]
async fn fill_login_prints_who_it_filled_and_never_the_password() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("browser.sock");
    let listener = clast_browser_os::local::Listener::bind(&socket).unwrap();
    let logins = FakeLogins::default();
    logins.save("https://example.test", "example.test", "ada", PASSWORD);
    let (service, owner) = Service::new(LoginEngine(logins.clone()), dir.path().join("files"));
    // The person answers the join prompt here.
    service.set_auto_allow_join(false);
    tokio::spawn(service.serve(listener));
    let grant = Client::connect(&socket, &owner)
        .await
        .unwrap()
        .create_workspace()
        .await
        .unwrap();

    // A profile window the agent joins by approval.
    let mut requests = Client::connect(&socket, &grant.host_token)
        .await
        .unwrap()
        .subscribe()
        .await
        .unwrap();
    let mut host = Client::connect(&socket, &grant.host_token).await.unwrap();
    host.browser()
        .set_profile_joinable("Clast Browser")
        .await
        .unwrap();
    let mut profile = ProfileHost::attach(Client::connect(&socket, &owner).await.unwrap())
        .await
        .unwrap();
    let joining = {
        let (socket, workspace) = (socket.clone(), grant.workspace.clone());
        tokio::spawn(async move {
            let mut pairing = Client::pair(&socket).await.unwrap();
            pairing.request_join(&workspace, "agent").await.unwrap()
        })
    };
    let request = loop {
        if let Some(Event::JoinRequested { request, .. }) = requests.next().await.unwrap() {
            break request;
        }
    };
    host.browser()
        .allow_join(request, JoinScope::ThisTime)
        .await
        .unwrap();
    let joined = joining.await.unwrap();

    let mut agent = Client::connect(&socket, &joined.token).await.unwrap();
    let tab = agent
        .open_tab(Some("https://example.test/login"))
        .await
        .unwrap();
    let snapshot = agent.snapshot(&tab).await.unwrap().content.text;
    let field = snapshot
        .split_once("[ref=")
        .unwrap()
        .1
        .split(']')
        .next()
        .unwrap();
    let fill = ["fill-login", tab.0.as_str(), field];

    let answering = tokio::spawn(async move {
        let Some(Event::LoginFillRequested { request, name, .. }) = profile.next().await.unwrap()
        else {
            panic!("expected a login fill request");
        };
        profile
            .allow_login_fill(request, SigninScope::ThisTime, None)
            .await
            .unwrap();
        (name, profile)
    });
    let (code, out, err) = run(&socket, &joined.token, &fill).await;
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        out,
        "filled the saved login ada of example.test into the password field; the password stays hidden: [secret]\n"
    );
    assert!(!out.contains(PASSWORD) && !err.contains(PASSWORD));
    assert_eq!(logins.filled(), [("ada".into(), PASSWORD.into())]);
    let (name, _profile) = answering.await.unwrap();
    assert_eq!(name, "agent");

    // A workspace token that did not join is refused, with what to do.
    let (code, out, err) = run(&socket, &grant.token, &fill).await;
    assert_eq!((code, out.as_str()), (1, ""), "{err}");
    assert!(err.contains("Forbidden"), "{err}");
    let advice = if cfg!(target_os = "macos") {
        "may fill saved logins"
    } else {
        "Saved logins need the Clast Browser app on a Mac for now."
    };
    assert!(err.contains(advice), "{err}");

    let (code, _, err) = run(&socket, &joined.token, &["fill-login", "t1"]).await;
    assert_eq!(code, 2, "{err}");
}
