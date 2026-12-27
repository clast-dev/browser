//! #608's dependency direction, checked on the workspace's real graph:
//! `mcp, cli, bench, shell → sdk → protocol ← engine ← service`. The backends
//! depend on `engine`, which uses the protocol's `Capability` type.
//! Native views host WebKit and personal Chromium,
//! and draw the agent cursor with `cursor`, which depends on none of them.
//! The hosted backend (#676) also speaks the host messages of `protocol`: it
//! forwards calls to an app, so those types are its interface.
//! The SDK reaches the browser only through the protocol. The service and
//! the SDK may use `os`, as may the shell and browser backends.

use std::collections::{BTreeMap, BTreeSet};
use std::process::Command;

use serde_json::Value;

/// Workspace crates each workspace crate may depend on, in any dependency
/// kind (normal, build and dev).
const ALLOWED: &[(&str, &[&str])] = &[
    ("clast-browser-protocol", &[]),
    ("clast-browser-engine", &["clast-browser-protocol"]),
    ("clast-browser-engine-fake", &["clast-browser-engine"]),
    // The operating system's parts (#515) know no other crate.
    ("clast-browser-os", &[]),
    ("clast-browser-movie", &["clast-browser-os"]),
    (
        "clast-browser-engine-chromium",
        &[
            "clast-browser-engine",
            "clast-browser-movie",
            "clast-browser-os",
        ],
    ),
    (
        "clast-browser-engine-webkit",
        &["clast-browser-engine", "clast-browser-os"],
    ),
    (
        "clast-browser-engine-firefox",
        &["clast-browser-engine", "clast-browser-os"],
    ),
    (
        "clast-browser-engine-hosted",
        &["clast-browser-engine", "clast-browser-protocol"],
    ),
    (
        "clast-browser-service",
        &[
            "clast-browser-protocol",
            "clast-browser-engine",
            "clast-browser-engine-chromium",
            "clast-browser-engine-hosted",
            // A Firefox workspace's host process (`firefox-host`) is the
            // service's own binary: it runs the engine and speaks the host
            // role of the SDK.
            "clast-browser-engine-firefox",
            "clast-browser-os",
            "clast-browser-sdk",
        ],
    ),
    (
        "clast-browser-sdk",
        &["clast-browser-protocol", "clast-browser-os"],
    ),
    // The agent cursor (#818) knows no other crate and no platform.
    ("clast-browser-cursor", &[]),
    // The avatar generator (#20) likewise knows no other crate.
    ("clast-browser-avatar", &[]),
    // The Chrome-family importer (#100) reads files and knows no other crate.
    ("clast-browser-import", &[]),
    // A browser UI's logic without its widgets (#524); `crates/kit/tests`
    // keeps UI crates out of its whole graph.
    (
        "clast-browser-kit",
        &["clast-browser-sdk", "clast-browser-import"],
    ),
    (
        "clast-browser-view",
        &[
            "clast-browser-sdk",
            "clast-browser-engine",
            // Personal Chromium is hosted by the view, outside agent workspaces.
            "clast-browser-engine-chromium",
            "clast-browser-engine-webkit",
            "clast-browser-cursor",
        ],
    ),
    ("clast-browser-mcp", &["clast-browser-sdk"]),
    // One `clast-browser` binary runs the service and the MCP server (#928).
    (
        "clast-browser-cli",
        &[
            "clast-browser-sdk",
            "clast-browser-service",
            "clast-browser-mcp",
            "clast-browser-os",
        ],
    ),
    // The settings view (#27) edits the cursor's settings file directly.
    (
        "clast-browser-shell",
        &[
            "clast-browser-sdk",
            "clast-browser-kit",
            "clast-browser-view",
            "clast-browser-cursor",
            "clast-browser-avatar",
            "clast-browser-movie",
            "clast-browser-os",
            // The shell reads a Chrome profile when the person requests import.
            "clast-browser-import",
        ],
    ),
    // The memory bench (#613) drives running daemons as a client.
    ("clast-browser-bench", &["clast-browser-sdk"]),
];

/// Extra workspace crates allowed as dev-dependencies only: the service's
/// tests drive it with a fake engine and the native view host. The MCP
/// adapter's and the CLI's tests run a real service in-process. The view's
/// tests check its host hello against what the hosted backend accepts (#947).
/// The CLI's tests also run the kit's tab control over `bridge` (#897), which
/// only its binary has.
const DEV_ONLY: &[(&str, &[&str])] = &[
    ("clast-browser-view", &["clast-browser-engine-hosted"]),
    (
        "clast-browser-service",
        &["clast-browser-engine-fake", "clast-browser-view"],
    ),
    (
        "clast-browser-mcp",
        &[
            "clast-browser-service",
            "clast-browser-engine",
            "clast-browser-engine-fake",
            "clast-browser-engine-chromium",
            "clast-browser-os",
        ],
    ),
    (
        "clast-browser-cli",
        &[
            "clast-browser-engine",
            "clast-browser-engine-fake",
            "clast-browser-kit",
        ],
    ),
    // The shell drives session and note commands over a real service using
    // a fake engine, without starting a browser process.
    (
        "clast-browser-shell",
        &[
            "clast-browser-engine",
            "clast-browser-engine-fake",
            "clast-browser-service",
        ],
    ),
    // Its tests install Firefox in the cache directory Chromium uses.
    (
        "clast-browser-engine-firefox",
        &["clast-browser-engine-chromium"],
    ),
];

fn dev_only(name: &str) -> &'static [&'static str] {
    DEV_ONLY
        .iter()
        .find(|(n, _)| *n == name)
        .map_or(&[], |(_, deps)| deps)
}

#[test]
fn workspace_crates_depend_only_in_the_allowed_direction() {
    let out = Command::new(env!("CARGO"))
        .args([
            "metadata",
            "--format-version",
            "1",
            "--no-deps",
            "--offline",
        ])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .expect("cargo metadata runs");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let meta: Value = serde_json::from_slice(&out.stdout).unwrap();

    let packages = meta["packages"].as_array().unwrap();
    let members: BTreeSet<&str> = packages.iter().filter_map(|p| p["name"].as_str()).collect();
    let mut actual: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for p in packages {
        let deps = p["dependencies"].as_array().unwrap();
        actual.insert(
            p["name"].as_str().unwrap(),
            deps.iter()
                .filter_map(|d| {
                    let name = d["name"].as_str()?;
                    let dev = d["kind"].as_str() == Some("dev");
                    members.contains(name).then_some((name, dev))
                })
                .filter(|&(name, dev)| {
                    // A dev-only allowance does not apply to normal use.
                    !(dev && dev_only(p["name"].as_str().unwrap()).contains(&name))
                })
                .map(|(name, _)| name)
                .collect(),
        );
    }

    let expected: BTreeMap<&str, BTreeSet<&str>> = ALLOWED
        .iter()
        .map(|(k, v)| (*k, v.iter().copied().collect()))
        .collect();
    assert_eq!(
        actual.keys().collect::<Vec<_>>(),
        expected.keys().collect::<Vec<_>>(),
        "a workspace crate was added or removed: list it in ALLOWED"
    );
    for (name, deps) in &actual {
        let extra: Vec<_> = deps.difference(&expected[name]).collect();
        assert!(extra.is_empty(), "{name} must not depend on {extra:?}");
    }
}
