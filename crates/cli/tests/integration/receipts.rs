//! #898: a change run with `--action ID` leaves a receipt that a later run
//! looks up with `receipt ID`, since each run is its own connection.

use clast_browser_engine::fake::FakeEngine;
use clast_browser_sdk::Client;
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
async fn a_change_with_an_action_id_has_a_receipt() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("browser.sock");
    let listener = clast_browser_os::local::Listener::bind(&socket).unwrap();
    let (service, owner) = Service::new(FakeEngine, dir.path().join("files"));
    tokio::spawn(service.serve(listener));
    let grant = Client::connect(&socket, &owner)
        .await
        .unwrap()
        .create_workspace()
        .await
        .unwrap();
    let token = grant.token.as_str();

    let (code, out, err) = run(&socket, token, &["--action", "open-1", "open"]).await;
    assert_eq!((code, out.as_str()), (0, "t1\n"), "{err}");
    let (code, out, err) = run(&socket, token, &["receipt", "open-1"]).await;
    assert_eq!(code, 0, "{err}");
    assert_eq!(out, "receipt open-1: done: the change ran\ntab: t1\n");

    // The id stays held: a second change with it runs nothing.
    let navigate = ["--action", "open-1", "navigate", "t1", "about:blank"];
    let (code, _, err) = run(&socket, token, &navigate).await;
    assert_eq!(code, 1);
    assert!(err.contains("DuplicateAction"), "{err}");

    let (code, out, err) = run(&socket, token, &["receipt", "never-sent"]).await;
    assert_eq!(code, 0, "{err}");
    assert!(out.starts_with("receipt never-sent: not_found: "), "{out}");

    // Only a change takes an id; anything else is usage, before connecting.
    for args in [
        &["--action", "a1", "tabs"][..],
        &["--action", "a1", "receipt", "a1"],
        &["--action"],
        &["--action", "a1"],
    ] {
        let (code, _, err) = run(&socket, token, args).await;
        assert_eq!(code, 2, "{args:?}: {err}");
        assert!(err.starts_with("usage: clast-browser"), "{args:?}: {err}");
    }
}
