//! The kit stays free of windowing and native UI crates (#524), on every
//! target: `Cargo.lock` lists each package's dependencies for all of them.

use std::collections::{BTreeSet, HashMap};

const KIT: &str = "clast-browser-kit";

/// Not even through another crate.
fn banned_anywhere(name: &str) -> bool {
    name.starts_with("gpui")
        || name.starts_with("objc2")
        || matches!(name, "clast-browser-view" | "clast-browser-shell")
}

/// Not as the kit's own dependency. `windows-sys` may come through the SDK.
fn banned_direct(name: &str) -> bool {
    banned_anywhere(name) || matches!(name, "windows-sys" | "ksni" | "tray-icon")
}

/// Each package's name and the names of its dependencies. A name with more
/// than one version merges them, which only makes the check stricter.
fn lock_graph() -> HashMap<String, BTreeSet<String>> {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../Cargo.lock");
    let text = std::fs::read_to_string(path).expect("read Cargo.lock");
    let lock: toml_edit::DocumentMut = text.parse().expect("parse Cargo.lock");
    let mut graph: HashMap<String, BTreeSet<String>> = HashMap::new();
    for package in lock["package"]
        .as_array_of_tables()
        .expect("Cargo.lock lists packages")
    {
        let name = package["name"].as_str().expect("package name").to_owned();
        let deps = package
            .get("dependencies")
            .and_then(|deps| deps.as_array())
            .into_iter()
            .flatten()
            .filter_map(|dep| dep.as_str())
            .map(|dep| dep.split(' ').next().unwrap_or(dep).to_owned());
        graph.entry(name).or_default().extend(deps);
    }
    graph
}

#[test]
fn the_kit_depends_on_no_ui_crate() {
    let graph = lock_graph();
    let direct = graph.get(KIT).expect("the kit is in Cargo.lock");
    let bad_direct: Vec<_> = direct.iter().filter(|dep| banned_direct(dep)).collect();
    assert!(bad_direct.is_empty(), "{KIT} depends on {bad_direct:?}");

    let mut seen = BTreeSet::new();
    let mut queue: Vec<(&str, Vec<&str>)> = vec![(KIT, vec![KIT])];
    let mut bad = Vec::new();
    while let Some((name, path)) = queue.pop() {
        for dep in graph.get(name).into_iter().flatten() {
            let mut path = path.clone();
            path.push(dep);
            if banned_anywhere(dep) {
                bad.push(path.join(" -> "));
            } else if seen.insert(dep.as_str()) {
                queue.push((dep, path));
            }
        }
    }
    assert!(bad.is_empty(), "UI crates reach {KIT}:\n{}", bad.join("\n"));
}
