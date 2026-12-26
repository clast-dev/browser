//! #162: `request-site-signin SITE` asks the profile host for the person's
//! sign-in, reporting the working directory as the project, and prints the
//! copied and refused counts; without a profile host it says how to get one.

use clast_browser_engine_fake::{CookieEngine, FakeJars};
use clast_browser_sdk::{Client, Event, ProfileHost, SigninScope, SiteCookie};
use clast_browser_service::Service;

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
async fn request_site_signin_prints_what_it_copied_and_why_it_cannot() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("browser.sock");
    let listener = clast_browser_os::local::Listener::bind(&socket).unwrap();
    let jars = FakeJars::default();
    jars.refuse("blocked");
    let (service, owner) = Service::new(CookieEngine(jars), dir.path().join("files"));
    tokio::spawn(service.serve(listener));
    let grant = Client::connect(&socket, &owner)
        .await
        .unwrap()
        .create_workspace()
        .await
        .unwrap();
    let ask = ["request-site-signin", "example.test"];

    let (code, out, err) = run(&socket, &grant.token, &ask).await;
    assert_eq!((code, out.as_str()), (1, ""), "{err}");
    assert!(err.contains("HostUnavailable"), "{err}");
    // #927: opening the app helps only where it holds the person's sign-ins.
    let mac = cfg!(target_os = "macos");
    assert_eq!(err.contains("ask the person to open it"), mac, "{err}");
    assert_eq!(err.contains("app on a Mac for now"), !mac, "{err}");

    let mut host = ProfileHost::attach(Client::connect(&socket, &owner).await.unwrap())
        .await
        .unwrap();
    let answering = tokio::spawn(async move {
        let Some(Event::SiteSigninRequested {
            request, project, ..
        }) = host.next().await.unwrap()
        else {
            panic!("expected a site sign-in request");
        };
        let cookie = |name: &str| SiteCookie {
            name: name.into(),
            value: "1".into(),
            domain: ".example.test".into(),
            path: "/".into(),
            expires: Some(4_000_000_000),
            secure: true,
            http_only: false,
            same_site: None,
        };
        let cookies = vec![cookie("sid"), cookie("blocked")];
        host.allow_site_signin(request, SigninScope::Site, cookies)
            .await
            .unwrap();
        (project, host)
    });
    let (code, out, err) = run(&socket, &grant.token, &ask).await;
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        out,
        "signed in to example.test: copied 1 cookie, approved always for this site, until the person revokes it; refused 1: blocked\n"
    );
    let (project, _host) = answering.await.unwrap();
    assert!(project.is_some(), "the CLI reports its working directory");

    let (code, _, err) = run(&socket, &grant.token, &["request-site-signin"]).await;
    assert_eq!(code, 2, "{err}");
}
