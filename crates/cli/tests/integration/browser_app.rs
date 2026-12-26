//! #532: `app set|show|reset` chooses the program that is the visible
//! browser.

use std::path::Path;

use clast_browser_engine_fake::FakeEngine;
use clast_browser_service::Service;

/// Runs the CLI in `state`: exit code, stdout, stderr.
async fn run(state: &Path, unattended: bool, args: &[&str]) -> (i32, String, String) {
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_clast-browser"));
    command
        .args(args)
        .current_dir(state)
        .env_clear()
        .env("CLAST_BROWSER_STATE_DIR", state);
    if unattended {
        command.env("CLAST_BROWSER_UNATTENDED", "1");
    }
    let out = command.output().await.unwrap();
    (
        out.status.code().unwrap(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[tokio::test]
async fn the_person_chooses_the_browser_app_and_goes_back() {
    let dir = tempfile::tempdir().unwrap();
    // Where the CLI resolves a relative path to: past macOS's link to the
    // temporary directory. Windows would add `\\?\` to it.
    #[cfg(unix)]
    let state = &dir.path().canonicalize().unwrap();
    #[cfg(windows)]
    let state = dir.path();
    let (service, owner) = Service::new(FakeEngine, state.join("files"));
    std::fs::write(state.join("owner-token"), &owner).unwrap();
    let listener = clast_browser_os::local::Listener::bind(state.join("browser.sock")).unwrap();
    tokio::spawn(service.serve(listener));
    std::fs::write(state.join("my-app"), "").unwrap();

    let default = (0, "Clast Browser (default)\n".to_owned(), String::new());
    assert_eq!(run(state, false, &["app", "show"]).await, default);

    let set = |program| ["app", "set", "--socket", "my.sock", program, "--quiet"];
    let (code, _, err) = run(state, false, &set("no-app")).await;
    assert_eq!(code, 1, "{err}");
    assert!(err.contains("there is no program at"), "{err}");
    // After the program, `--help` is that program's own argument (#924).
    let own_help = ["app", "set", "--socket", "my.sock", "no-app", "--help"];
    let (code, _, err) = run(state, false, &own_help).await;
    assert_eq!(code, 1, "{err}");
    assert!(err.contains("there is no program at"), "{err}");
    // Nobody is there to choose.
    let (code, _, err) = run(state, true, &set("my-app")).await;
    assert_eq!(code, 1, "{err}");
    assert!(err.contains("CLAST_BROWSER_UNATTENDED"), "{err}");
    assert_eq!(run(state, false, &["app", "show"]).await, default);

    let (code, _, err) = run(state, false, &set("my-app")).await;
    assert_eq!(code, 0, "{err}");
    let (code, out, _) = run(state, false, &["app", "show"]).await;
    let shown = format!(
        "program\t{}\narg\t--quiet\nsocket\t{}\n",
        state.join("my-app").display(),
        state.join("my.sock").display()
    );
    assert_eq!((code, out), (0, shown));

    assert_eq!(run(state, false, &["app", "reset"]).await.0, 0);
    assert_eq!(run(state, false, &["app", "show"]).await, default);
    let (code, _, err) = run(state, false, &["app", "set", "my-app"]).await;
    assert_eq!(code, 2, "a socket is required: {err}");
}
