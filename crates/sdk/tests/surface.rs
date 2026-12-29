//! `Client` keeps a small core; everything else is an optional module reached
//! through its own handle (#535). A new public method on `Client` must be
//! added to one of the lists below, which makes that choice a reviewed one.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

/// Needs the engine or the service, and more than one feature needs it.
const CORE: &[&str] = &[
    // Connecting.
    "connect",
    "connect_negotiated",
    "connect_reporting",
    "connect_private",
    "hello_private",
    "pair",
    "peer_pid",
    "multiplex",
    "role",
    "take_notice",
    "last_identity",
    "last_close_reason",
    // Workspaces, joining one, and what it supports.
    "create_workspace",
    "create_workspace_on",
    "create_keyed_workspace",
    "resume_session",
    "request_join",
    "claim_tab",
    "claim_tab_grant",
    "request_join_from",
    "request_feature_join",
    "report_context",
    "request_own_space",
    "list_joinable",
    "open_browser",
    "workspace_capabilities",
    "session_capabilities",
    "usage",
    // Asking the person to come to the tab.
    "request_human",
    "resolve_human",
    // Tabs and navigation.
    "open_tab",
    "close_tab",
    "list_tabs",
    "list_downloads",
    "tab_info",
    "select_tab",
    "navigate",
    "back",
    "forward",
    "reload",
    "stop",
    "set_viewport",
    "emulate_media",
    "emulate_device",
    // Input and dialogs.
    "click",
    "type_text",
    "press",
    "key_down",
    "key_up",
    "fill",
    "select_option",
    "pointer",
    "pointer_observed",
    "paste",
    "upload",
    "upload_paths",
    "answer_dialog",
    // Reading the page, events and picking an element.
    "snapshot",
    "snapshot_scoped",
    "screenshot",
    "screenshot_of",
    "subscribe",
    "pick_start",
    "pick_cancel",
    // The action id of the next change: receipts (`automation`) and the
    // network cursor (`inspect`) both name a change by it.
    "set_action",
];

/// Handles of the optional modules, one per Cargo feature.
const MODULES: &[&str] = &[
    "anchors",
    "overlay",
    "automation",
    "browser",
    "inspect",
    "notes",
    "recording",
    "signin",
];

/// Public method names in every top-level `impl Client` block under `dir`,
/// whatever `cfg` they carry.
fn client_methods(dir: &Path) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            names.extend(client_methods(&path));
            continue;
        }
        if path.extension().is_none_or(|e| e != "rs") {
            continue;
        }
        let source = fs::read_to_string(&path).unwrap();
        let mut in_client = false;
        for line in source.lines() {
            if line == "impl Client {" {
                in_client = true;
            } else if line == "}" {
                in_client = false;
            } else if in_client {
                let rest = line
                    .strip_prefix("    pub ")
                    .map(|r| r.strip_prefix("async ").unwrap_or(r));
                if let Some(name) = rest.and_then(|r| r.strip_prefix("fn ")) {
                    let end = name.find(['(', '<']).unwrap();
                    names.insert(name[..end].to_owned());
                }
            }
        }
    }
    names
}

#[test]
fn every_public_client_method_is_core_or_a_module() {
    let found = client_methods(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src"));
    let mut listed = BTreeSet::new();
    for name in CORE.iter().chain(MODULES) {
        assert!(listed.insert(name.to_string()), "{name} is listed twice");
    }
    let unlisted: Vec<_> = found.difference(&listed).collect();
    assert!(
        unlisted.is_empty(),
        "new public methods on Client: {unlisted:?}. Put them in a module \
         (its own feature and handle), or add them to CORE only if they need \
         the engine or the service and more than one feature needs them."
    );
    let gone: Vec<_> = listed.difference(&found).collect();
    assert!(gone.is_empty(), "listed but no longer on Client: {gone:?}");
}
