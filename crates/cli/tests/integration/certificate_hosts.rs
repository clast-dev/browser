//! `clast-browser certificate-hosts` (#621) in a private test workspace.

use std::borrow::Cow;
use std::process::Output;

use super::workflow::{Browser, stdout};

#[path = "../../../../tests/support/https.rs"]
mod https;

fn stderr(out: &Output) -> Cow<'_, str> {
    assert!(!out.status.success(), "{out:?}");
    String::from_utf8_lossy(&out.stderr)
}

#[tokio::test]
async fn the_cli_accepts_a_local_hosts_certificate_and_drops_it() {
    let (browser, port) = (Browser::start_private().await, https::serve().await);
    let url = format!("https://localhost:{port}/");
    let run = async |args: &[&str]| browser.run(args, None).await;
    let untrusted = "ERR_CERT_AUTHORITY_INVALID";

    let failed = run(&["open", &url]).await;
    assert!(stderr(&failed).contains(untrusted), "{failed:?}");
    let none = run(&["certificate-hosts"]).await;
    assert_eq!(stdout(&none), "no certificate hosts\n");
    let refused = run(&["certificate-hosts", "add", "*.localhost"]).await;
    assert!(
        stderr(&refused).contains("one exact local host"),
        "{refused:?}"
    );

    let added = run(&["certificate-hosts", "add", "localhost"]).await;
    assert_eq!(stdout(&added), "localhost\n");
    let opened = run(&["open", &url]).await;
    assert!(opened.status.success(), "{opened:?}");

    let left = run(&["certificate-hosts", "remove", "localhost"]).await;
    assert!(
        stdout(&left).starts_with("no certificate hosts\n"),
        "{left:?}"
    );
    let failed = run(&["open", &url]).await;
    assert!(stderr(&failed).contains(untrusted), "{failed:?}");
}
