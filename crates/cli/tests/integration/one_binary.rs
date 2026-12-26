//! #928: `clast-browser` also runs the MCP server and the service. The
//! service started as `clast-browser serve` is covered in autostart.rs.

use std::io::Write;
use std::process::{Command, Output, Stdio};

use serde_json::{Value, json};

fn clast_browser(args: &[&str], stdin: &str) -> Output {
    let state = tempfile::tempdir().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_clast-browser"))
        .args(args)
        .env_remove("CLAST_BROWSER_TOKEN")
        .env_remove("CLAST_BROWSER_SOCKET")
        .env("CLAST_BROWSER_STATE_DIR", state.path())
        .env("CLAST_BROWSER_AUTOSTART", "off")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Dropping stdin closes it, which ends the MCP server.
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

#[test]
fn mcp_serves_on_stdio() {
    let messages = [
        json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "test", "version": "0" } } }),
        json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
    ];
    let input: String = messages.iter().map(|m| format!("{m}\n")).collect();
    let out = clast_browser(&["mcp"], &input);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(!stderr.contains("deprecated"), "{stderr}");
    let replies: Vec<Value> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(replies[0]["result"]["protocolVersion"], "2025-06-18");
    let tools = replies[1]["result"]["tools"].as_array().unwrap();
    assert!(tools.iter().any(|t| t["name"] == "snapshot"), "{tools:?}");
}

#[test]
fn mcp_takes_no_arguments() {
    let out = clast_browser(&["mcp", "extra"], "");
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).starts_with("usage: clast-browser"));
}

#[test]
fn serve_names_itself_in_its_usage() {
    let usage = "usage: clast-browser serve --socket PATH";
    let out = clast_browser(&["serve", "--help"], "");
    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.starts_with(usage), "{stdout}");
    let out = clast_browser(&["serve"], "");
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.starts_with(usage), "{stderr}");
}

/// The app's install script links `clast-browser` and asks the link which
/// build it runs, so the build id is the whole of `--version`'s output.
#[test]
fn version_prints_the_build_id() {
    let out = clast_browser(&["--version"], "");
    let build = option_env!("CLAST_BROWSER_BUILD").unwrap_or(env!("CARGO_PKG_VERSION"));
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout), format!("{build}\n"));
    assert!(!clast_browser(&["--version", "x"], "").status.success());
}
