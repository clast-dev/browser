//! A bad command prints usage and exits 2 before any setup, so it never
//! waits on the service (OCR finding on 8a8b4dd).

use std::process::Command;

/// A state directory nobody can make: Windows lets a user make one at the root.
const NO_DIR: &str = if cfg!(windows) {
    concat!(env!("CARGO_MANIFEST_DIR"), "\\Cargo.toml\\state")
} else {
    "/nonexistent/clast-browser"
};

fn run(args: &[&str]) -> (i32, String) {
    let (code, _, stderr) = output(args);
    (code, stderr)
}

fn output(args: &[&str]) -> (i32, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_clast-browser"))
        .args(args)
        .env_remove("CLAST_BROWSER_TOKEN")
        .env_remove("CLAST_BROWSER_SOCKET")
        .env_remove("CLAST_BROWSER_MODE")
        .env("CLAST_BROWSER_STATE_DIR", NO_DIR)
        .output()
        .unwrap();
    (
        out.status.code().unwrap(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn mcp_rejects_invalid_mode_and_an_explicit_engine_in_visible_mode() {
    let (code, stderr) = run(&["mcp", "--mode", "other"]);
    assert_eq!(code, 2, "{stderr}");
    assert!(stderr.contains("unknown MCP mode \"other\""), "{stderr}");

    for flags in [
        ["--mode", "visible", "--engine", "auto"],
        ["--engine", "chromium", "--mode", "visible"],
    ] {
        let [first, value, second, other] = flags;
        let (code, stderr) = run(&["mcp", first, value, second, other]);
        assert_eq!(code, 2, "{stderr}");
        assert!(
            stderr.contains("cannot be combined with --engine"),
            "{stderr}"
        );
    }
}

#[test]
fn bad_commands_print_usage_without_touching_the_service() {
    for args in [
        &[][..],
        &["navigate", "t1"],
        &["bogus"],
        &["tabs", "extra"],
        &["network", "t1", "--url"],
        &["network", "t1", "--since"],
        &["network-messages", "t1"],
        &["network-messages", "t1", "r1", "--limit", "x"],
        &["request", "t1"],
        &["request", "t1", "r1", "--max-bytes", "x"],
        &["scripts", "t1", "--search"],
        &["scripts", "t1", "--line", "x"],
        &["site-brief"],
        &["site-brief", "--json"],
        &["site-brief", "t1", "--json"],
        &["site-brief", "t1", "--other", "brief.json"],
        &["accessibility"],
        &["accessibility", "t1", "--xml"],
        &["inspect", "t1"],
        &["inspect", "t1", "--selector"],
        &["inspect", "t1", "e1", "--selector", "li"],
        &["inspect", "t1", "e1", "--depth", "x"],
        &["snapshot", "t1", "--depth"],
        &["snapshot", "t1", "--depth", "x"],
        &["snapshot", "t1", "--ref", "e1", "--selector", "form"],
        &["snapshot", "t1", "--bogus"],
        &["pointer", "t1", "e1"],
        &["pointer", "t1", "e1", "{\"kind\":\"spin\"}"],
        &[
            "pointer",
            "t1",
            "e1",
            "{\"kind\":\"hover\",\"x\":1,\"y\":1}",
            "--bogus",
        ],
        &[
            "pointer",
            "t1",
            "e1",
            "{\"kind\":\"hover\",\"x\":1,\"y\":1}",
            "--observation",
        ],
        &["run"],
        &["run", "flow", "--tab", "t1"],
        &["run", "--var", "a=1"],
        &["run", "flow", "--session", "w1", "--var", "novalue"],
        &[
            "run",
            "flow",
            "--session",
            "w1",
            "--var",
            "a=1",
            "--var",
            "a=2",
        ],
        &["run", "flow", "--session", "w1", "--tab"],
        &["run", "flow", "--bogus"],
        &["journal", "save", "w1", "--from", "a", "--to", "b"],
        &[
            "journal", "save", "w1", "--from", "a", "--from", "b", "--to", "c", "--name", "n",
        ],
        &["journal", "save", "--from", "a", "--to", "b", "--name", "n"],
        &["screenshot", "t1", "shot.png", "--ref"],
        &["screenshot", "t1", "shot.png", "--full", "e1"],
    ] {
        let (code, stderr) = run(args);
        assert_eq!(code, 2, "{args:?}: {stderr}");
        assert!(
            stderr.starts_with("usage: clast-browser"),
            "{args:?}: {stderr}"
        );
    }
}

/// #924: `--help` and `-h` print the usage on standard output.
#[test]
fn help_after_any_command_prints_the_usage() {
    for args in [
        &["--help"][..],
        &["-h"],
        &["--version", "--help"],
        &["mcp", "--help"],
        &["compare-screenshots", "-h"],
        &["tabs", "--help"],
        &["type", "--help"],
        &["type", "t1", "--help"],
        &["paste", "--help"],
        &["screenshot", "t1", "--help"],
        &["snapshot", "t1", "--depth", "2", "-h"],
        &["scripts", "t1", "--help"],
        &["request-human", "t1", "--resolved", "--help"],
        &["config", "set", "--help"],
        &["sessions", "--help"],
        &["app", "set", "--help"],
        &["run", "flow", "--help"],
        &["--action", "--help"],
        &["--action", "a1", "fill", "--help"],
    ] {
        let (code, stdout, stderr) = output(args);
        assert_eq!(code, 0, "{args:?}: {stderr}");
        assert!(
            stdout.starts_with("usage: clast-browser"),
            "{args:?}: {stdout}"
        );
        assert_eq!(stderr, "", "{args:?}");
    }
}

/// `--help` where a command takes free text is that text: these go on to
/// the missing token.
#[test]
fn help_as_free_text_is_not_a_request_for_help() {
    for args in [
        &["type", "t1", "e1", "--help"][..],
        &["fill", "t1", "e1", "-h"],
        &["select-option", "t1", "e1", "-h"],
        &["paste", "t1", "--help"],
        &["paste", "t1", "e1", "--help"],
        &["answer-dialog", "t1", "accept", "--help"],
        &["request-human", "t1", "other", "--help"],
        &["scripts", "t1", "--search", "--help"],
        &["network", "t1", "--url", "-h"],
        &["--action", "a1", "type", "t1", "e1", "--help"],
    ] {
        let (code, stdout, stderr) = output(args);
        assert_eq!(code, 1, "{args:?}: {stdout}{stderr}");
        assert!(
            stderr.contains("clast-browser workspace"),
            "{args:?}: {stderr}"
        );
    }
}

#[test]
fn a_valid_command_without_a_token_says_how_to_get_one() {
    for args in [
        &["tabs"][..],
        &["select", "t1"],
        &["site-brief", "t1"],
        &["site-brief", "t1", "--json", "brief.json"],
        &[
            "pointer",
            "t1",
            "e1",
            "{\"kind\":\"drag\",\"path\":[[0,0],[1,1]]}",
            "--border",
            "--frac",
        ],
        &[
            "snapshot",
            "t1",
            "--selector",
            "form",
            "--depth",
            "2",
            "--interactive",
            "--max",
            "5",
        ],
        &["screenshot", "t1", "shot.png", "--ref", "e1"],
        &[
            "pointer",
            "t1",
            "e1",
            "{\"kind\":\"click\",\"x\":1,\"y\":1}",
            "--observation",
            "ob_0000000000000001",
        ],
    ] {
        let (code, stderr) = run(args);
        assert_eq!(code, 1, "{args:?}: {stderr}");
        assert!(
            stderr.contains("clast-browser workspace"),
            "{args:?}: {stderr}"
        );
    }
}

/// A non-UTF-8 screenshot path is accepted as a path (it fails on the
/// missing token, not on argument decoding); non-UTF-8 elsewhere is usage.
#[cfg(unix)]
#[test]
fn non_utf8_arguments_never_panic() {
    use std::os::unix::ffi::OsStrExt;
    let bad = std::ffi::OsStr::from_bytes(b"shot-\xff.png");
    let run = |args: &[&std::ffi::OsStr]| {
        Command::new(env!("CARGO_BIN_EXE_clast-browser"))
            .args(args)
            .env_remove("CLAST_BROWSER_TOKEN")
            .env("CLAST_BROWSER_STATE_DIR", "/nonexistent/clast-browser")
            .output()
            .unwrap()
    };
    let out = run(&["screenshot".as_ref(), "t1".as_ref(), bad]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("CLAST_BROWSER_TOKEN"));
    let out = run(&["snapshot".as_ref(), bad]);
    assert_eq!(out.status.code(), Some(2), "{out:?}");
}
