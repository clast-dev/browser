//! What an upload says about a file it cannot read (#793).

use clast_browser_sdk::{Error, ErrorCode, Tab, UploadSource};
use serde_json::json;

use super::workflow::Browser;

#[tokio::test]
async fn an_upload_names_the_file_it_cannot_read() {
    let mut browser = Browser::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (first, second) = (dir.path().join("first.txt"), dir.path().join("second.txt"));
    std::fs::write(&first, "first").unwrap();
    let [first_arg, missing] = [&first, &second].map(|path| path.to_str().unwrap());
    let reason = std::fs::metadata(&second).unwrap_err().to_string();
    let named = format!("{missing}: {reason}");

    // The files are read before the service hears of the call.
    let args = ["upload", "t1", "e1", first_arg, missing];
    let out = browser.run(&args, None).await;
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let said = String::from_utf8(out.stderr).unwrap();
    // The first line names the workspace.
    assert_eq!(
        said.lines().last(),
        Some(&*format!("clast-browser: {named}"))
    );

    let arguments = json!({ "tab": "t1", "ref": "e1", "paths": [first_arg, missing] });
    let reply = browser.mcp("upload", arguments).await;
    assert_eq!(reply["isError"], true, "{reply}");
    let said = reply["content"][0]["text"].as_str().unwrap();
    assert_eq!(said, format!("file: {named}"));

    match UploadSource::read(&second).await {
        Err(Error::File { path, .. }) => assert_eq!(path, second),
        other => panic!("{other:?}"),
    }
    let (tab, paths) = (Tab("t1".into()), [first.as_path(), second.as_path()]);
    match browser.client.upload_paths(&tab, "e1", &paths).await {
        Err(Error::File { path, source }) => {
            assert_eq!(path, second);
            assert_eq!(source.kind(), std::io::ErrorKind::NotFound);
        }
        other => panic!("{other:?}"),
    }

    // A refused call says nothing of the tab the reply before it was about.
    browser.client.open_tab(None).await.unwrap();
    assert!(browser.client.last_identity().is_some());
    let refused = browser.client.upload(&tab, "e1", &[]).await.unwrap_err();
    assert_eq!(refused.code(), Some(ErrorCode::BadRequest));
    assert!(browser.client.last_identity().is_none());

    let folder = dir.path().to_str().unwrap();
    let out = browser.run(&["upload", "t1", "e1", folder], None).await;
    let said = String::from_utf8(out.stderr).unwrap();
    assert!(
        said.contains(&format!("clast-browser: {folder}: not a regular file")),
        "{said}"
    );

    // No service: the socket file is what is missing.
    let nowhere = tempfile::tempdir().unwrap();
    let mut unconnected = browser.cli(&["upload", "t1", "e1", first_arg]);
    unconnected.env("CLAST_BROWSER_STATE_DIR", nowhere.path());
    let out = unconnected.output().await.unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let said = String::from_utf8(out.stderr).unwrap();
    assert!(said.contains("socket"), "{said}");
    assert!(!said.contains(first_arg), "{said}");
    browser.stop().await;
}
