//! What a command does when the reader of its output closes the pipe, as
//! `head` and `grep -q` do (#702).

use std::process::Stdio;

use clast_browser_sdk::{WorkspaceEngine, WorkspaceOptions};

use super::workflow::Browser;

/// A pipe that nobody reads.
fn closed() -> Stdio {
    let (_, writer) = std::io::pipe().unwrap();
    writer.into()
}

#[tokio::test]
async fn a_command_whose_reader_left_does_its_work_and_keeps_its_exit_code() {
    let mut browser =
        Browser::start_on(WorkspaceOptions::new(WorkspaceEngine::Chromium).private_test()).await;
    let code = async |browser: &Browser, args: &[&str]| {
        // `output()` would read it.
        let mut command = browser.cli(args);
        let child = command.stdout(closed()).stderr(Stdio::piped()).spawn();
        let out = child.unwrap().wait_with_output().await.unwrap();
        let said = String::from_utf8(out.stderr).unwrap();
        assert!(!said.contains("panicked"), "{said}");
        out.status.code()
    };
    assert_eq!(code(&browser, &["viewport-presets"]).await, Some(0));
    assert_eq!(code(&browser, &["open", "about:blank"]).await, Some(0));
    let tabs = browser.client.list_tabs().await.unwrap();
    assert_eq!(tabs.len(), 1, "{tabs:?}");
    // One that prints and then fails.
    let failing = ["run-page-script", &*tabs[0].tab.0, "throw 1"];
    assert_eq!(code(&browser, &failing).await, Some(1));

    // Nobody reads its errors either.
    let mut unknown = browser.cli(&["snapshot", "no-such-tab"]);
    let status = unknown.stdout(closed()).stderr(closed()).status().await;
    assert_eq!(status.unwrap().code(), Some(1));
    // It says on standard error where it runs.
    #[cfg(target_os = "linux")]
    {
        let full = std::fs::File::options().write(true).open("/dev/full");
        let status = browser.cli(&["tabs"]).stderr(full.unwrap()).status().await;
        assert_eq!(status.unwrap().code(), Some(1));
    }
    browser.stop().await;
}

/// It prints from the service's own code.
#[test]
fn installing_chromium_for_a_reader_that_left_succeeds() {
    let child = std::process::Command::new(env!("CARGO_BIN_EXE_clast-browser"))
        .args(["serve", "--install"])
        .stdout(closed())
        .stderr(Stdio::piped())
        .spawn();
    let out = child.unwrap().wait_with_output().unwrap();
    let said = String::from_utf8(out.stderr).unwrap();
    assert_eq!(out.status.code(), Some(0), "{said}");
}

/// `/dev/full` refuses every write, as a full disk does.
#[cfg(target_os = "linux")]
#[test]
fn output_that_cannot_be_written_is_an_error() {
    let full = std::fs::File::options().write(true).open("/dev/full");
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_clast-browser"))
        .arg("viewport-presets")
        .stdout(full.unwrap())
        .output()
        .unwrap();
    let said = String::from_utf8(out.stderr).unwrap();
    assert_eq!(out.status.code(), Some(1), "{said}");
    assert!(
        said.starts_with("clast-browser: writing the output failed: "),
        "{said}"
    );
}
