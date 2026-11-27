//! #928: `clast-browser-mcp` still serves for one release and says what
//! replaces it. contract.rs drives the server itself through this name.

use std::process::{Command, Stdio};

#[test]
fn the_old_name_serves_and_points_to_the_new_one() {
    let state = tempfile::tempdir().unwrap();
    // Closed stdin: the server starts and ends at once.
    let out = Command::new(env!("CARGO_BIN_EXE_clast-browser-mcp"))
        .env_remove("CLAST_BROWSER_TOKEN")
        .env_remove("CLAST_BROWSER_SOCKET")
        .env("CLAST_BROWSER_STATE_DIR", state.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(
        stderr.contains("deprecated; run `clast-browser mcp`"),
        "{stderr}"
    );
}
