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
    "request_join_from",
    "workspace_capabilities",
    "session_capabilities",
    // Tabs and navigation.
    "open_tab",
    "close_tab",
    "list_tabs",
    "tab_info",
    "select_tab",
    "navigate",
    "back",
    "forward",
    "reload",
    "stop",
    "set_viewport",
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
];

/// Handles of the optional modules, one per Cargo feature.
const MODULES: &[&str] = &["recording"];

/// Still flat on `Client`. Each later slice of #535 moves its methods into a
/// module and deletes them here; nothing new is added.
const NOT_YET_MOVED: &[&str] = &[
    "acknowledge_note",
    "acknowledge_note_at",
    "allow_join",
    "allow_join_in",
    "answer_join",
    "answer_note",
    "answer_note_at",
    "answer_watched_dialog",
    "attach_profile",
    "cancel_end",
    "clip_frame",
    "console",
    "create_note",
    "delete_space",
    "drive",
    "drive_copy",
    "drive_end",
    "drive_hover",
    "drive_popups",
    "edit_note",
    "end_session",
    "evidence",
    "fill_login",
    "focused",
    "follow_up_note",
    "hand_back",
    "history",
    "history_clear",
    "history_delete",
    "inspect",
    "journal_list",
    "journal_save",
    "journal_show",
    "list_dev_servers",
    "list_grants",
    "list_joinable",
    "list_notes",
    "list_sessions",
    "list_site_signins",
    "network",
    "network_messages",
    "note_claims",
    "note_image",
    "note_round_image",
    "open_browser",
    "pair",
    "peer_pid",
    "pick_clip",
    "receipt",
    "reopen_note",
    "reply_note",
    "report_context",
    "request_details",
    "request_human",
    "request_own_space",
    "request_site_signin",
    "resolve_human",
    "resolve_note",
    "response_body",
    "revive_session",
    "revoke_grant",
    "revoke_site_signin",
    "run_saved",
    "scripts",
    "send_notes",
    "send_tab_notes",
    "session_evidence",
    "session_tabs",
    "set_action",
    "set_joinable",
    "set_note_markers",
    "set_note_markers_outlined",
    "set_profile_joinable",
    "settings",
    "site_brief",
    "stats",
    "take_over",
    "usage",
    "watch",
    "watched_dialog",
    "workflow",
    "workflow_with_secrets",
    "working_project",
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
    for name in CORE.iter().chain(MODULES).chain(NOT_YET_MOVED) {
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
