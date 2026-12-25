//! What a command says about a file or standard input it cannot use (#834).

use super::workflow::{Browser, fixtures};

#[tokio::test]
async fn a_command_names_the_file_it_cannot_write() {
    let mut browser = Browser::start().await;
    let page = format!("{}/workflow.html", fixtures().await);
    let tab = browser.client.open_tab(Some(&page)).await.unwrap().0;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("no-such-folder").join("file");
    let reason = std::fs::write(&file, "").unwrap_err();
    let file = file.to_str().unwrap();

    for args in [
        &["screenshot", &*tab, file] as &[&str],
        &["site-brief", &*tab, "--json", file],
    ] {
        let out = browser.run(args, None).await;
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        let said = String::from_utf8(out.stderr).unwrap();
        let named = format!("clast-browser: {file}: {reason}");
        assert_eq!(said.lines().last(), Some(&*named));
    }
    browser.stop().await;
}

/// Reading a folder fails.
#[cfg(unix)]
#[tokio::test]
async fn a_failed_read_of_standard_input_is_no_socket_error() {
    let mut browser = Browser::start().await;
    let tab = browser.client.open_tab(None).await.unwrap().0;
    for args in [
        &["run-page-script", &*tab, "-"] as &[&str],
        &["request-rules", &*tab, "add", "-"],
    ] {
        let folder = std::fs::File::open("/").unwrap();
        let out = browser.cli(args).stdin(folder).output().await.unwrap();
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        let said = String::from_utf8(out.stderr).unwrap();
        assert!(said.contains("reading standard input: "), "{said}");
        assert!(!said.contains("socket"), "{said}");
    }
    browser.stop().await;
}
