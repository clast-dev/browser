//! Which checks a changed file needs, and which of them a host can run.
//! A path no rule knows gets the wider set.

use std::collections::BTreeSet;

// The window programs that protect each risky area.
const LOGINS: &[&str] = &["login_fill", "passwords"];
const SEPARATION: &[&str] = &["engine_host", "profile_store", "sessions", "spaces"];
const INPUT: &[&str] = &["embedded_view", "native_fixtures", "page_view"];
const HOSTING: &[&str] = &[
    "embedded_view",
    "engine_host",
    "hidden_host",
    "native_fixtures",
    "page_view",
    "tab_sleep",
];
const RISKY: &[&[&str]] = &[LOGINS, SEPARATION, INPUT, HOSTING];
/// The window programs that read `fixtures/`.
const FIXTURE_USERS: &[&str] = &[
    "embedded_view",
    "hidden_host",
    "native_fixtures",
    "page_view",
    "settings_view",
    "tab_sleep",
];

/// The source files, as `crate/path under src`, whose behavior each risky
/// window program asserts. A file runs every area of every program naming it.
const ASSERTS: &[(&str, &str)] = &[
    (
        "login_fill",
        "engine/passwords.rs service/decoded.rs service/journal.rs service/pairing.rs \
         service/profile.rs service/redact.rs service/secrets.rs shell/logins.rs \
         shell/macos/pairing.rs shell/macos/passwords.rs shell/macos/profile.rs \
         shell/macos/site_signin.rs",
    ),
    (
        "passwords",
        "shell/logins.rs shell/settings.rs shell/macos/import_keychain.rs \
         shell/macos/passwords.rs shell/macos/settings.rs shell/macos/settings/import.rs \
         shell/macos/settings/passwords.rs shell/macos/site_import.rs",
    ),
    (
        "engine_host",
        "engine-hosted/cookies.rs sdk/endpoint.rs service/hosted.rs service/signin.rs \
         service/spaces.rs service/tab_lifecycle.rs service/webkit_host.rs \
         shell/macos/engine_host.rs shell/macos/show.rs shell/macos/site_signin.rs",
    ),
    (
        "profile_store",
        "engine-hosted/cookies.rs service/pairing.rs service/profile.rs service/signin.rs \
         shell/settings.rs shell/macos/import_keychain.rs shell/macos/pairing.rs \
         shell/macos/passwords.rs shell/macos/profile.rs shell/macos/settings.rs \
         shell/macos/settings/import.rs shell/macos/site_import.rs shell/macos/site_signin.rs",
    ),
    (
        "sessions",
        "service/holds.rs service/identity.rs service/lease.rs service/marks.rs \
         service/pairing.rs service/sessions.rs shell/alerts.rs shell/drive.rs \
         shell/sessions.rs shell/macos/menu_bar.rs shell/macos/notify.rs \
         shell/macos/pairing.rs shell/macos/popup.rs shell/macos/sessions.rs \
         shell/macos/show.rs shell/macos/watch.rs",
    ),
    (
        "spaces",
        "service/sessions.rs service/spaces.rs shell/sessions.rs shell/macos/menu_bar.rs \
         shell/macos/pairing.rs shell/macos/sessions.rs shell/macos/show.rs \
         shell/macos/watch.rs",
    ),
    (
        "page_view",
        "engine/passwords.rs protocol/settings.rs service/claims.rs service/holds.rs \
         service/journal.rs service/lease.rs service/receipts.rs shell/drive.rs \
         shell/logins.rs shell/search.rs shell/settings.rs shell/macos/activity.rs \
         shell/macos/fill_offer.rs shell/macos/page_slot.rs shell/macos/pairing.rs \
         shell/macos/passwords.rs shell/macos/popup.rs shell/macos/save_offer.rs \
         shell/macos/watch.rs",
    ),
    (
        "embedded_view",
        "engine/keys.rs engine-hosted/pointer.rs service/history.rs service/holds.rs \
         service/hosted.rs service/inspect.rs service/scope.rs service/tab_lifecycle.rs",
    ),
    (
        "tab_sleep",
        "service/tab_lifecycle.rs shell/sleep.rs shell/macos/idle.rs \
         shell/macos/last_look.rs shell/macos/page_slot.rs",
    ),
    // `engine-webkit` runs every area by its crate; these are what it builds on.
    ("native_fixtures", "engine/keys.rs"),
    ("hidden_host", "engine-webkit/unthrottle.rs"),
];
/// Files no risky window program asserts. A file in neither list runs all.
const NO_AREA: &str = "\
    engine/fake.rs engine/page_json.rs protocol/site_brief.rs sdk/site_brief.rs sdk/start.rs \
    sdk/unit.rs service/activation.rs service/dev_servers.rs service/firefox_host.rs \
    service/install.rs service/saved.rs service/scripts.rs service/site_brief.rs \
    service/traffic.rs shell/agents.rs shell/history.rs shell/install.rs shell/login.rs \
    shell/status.rs shell/suggest.rs shell/update.rs shell/macos/address_suggestions.rs \
    shell/macos/history.rs shell/macos/login.rs shell/macos/settings/updates.rs \
    shell/macos/theme.rs";

/// A test program that opens real windows and takes the desktop lock.
#[derive(Debug, Clone)]
pub struct Program {
    /// Its directory under `crates/`.
    pub krate: String,
    pub name: String,
}

/// A path that differs from the base. A rename is its old and its new path.
#[derive(Debug)]
pub struct Change {
    pub path: String,
    /// The file names `target_os = "macos"`, before or after the change.
    pub mac_gated: bool,
    /// The file has Linux-only code, before or after the change.
    pub linux_gated: bool,
}

#[derive(Default)]
struct Rule {
    why: &'static str,
    /// Lint and test on a Mac: Linux does not compile the code.
    mac: bool,
    /// Run the real app or service and try the change.
    app: bool,
    licenses: bool,
    checker: bool,
    windows: Vec<&'static [&'static str]>,
    all_windows: bool,
    /// The one window program whose own source changed.
    program: Option<String>,
}

fn rule(path: &str, programs: &[Program]) -> Rule {
    let parts: Vec<&str> = path.split('/').collect();
    match parts.as_slice() {
        _ if path.ends_with(".md")
            || matches!(parts[0], "docs" | "LICENSE" | "NOTICE" | ".gitignore") =>
        {
            Rule {
                why: "docs",
                ..Rule::default()
            }
        }
        [".github", ..] => Rule {
            why: "CI and templates",
            ..Rule::default()
        },
        ["scripts", "check", ..] => Rule {
            why: "the check command",
            checker: true,
            ..Rule::default()
        },
        ["scripts", "licenses.sh"] | ["deny.toml" | "about.toml" | "about.hbs"] => Rule {
            why: "licence policy",
            licenses: true,
            ..Rule::default()
        },
        ["scripts", "mac-app.sh" | "mac-app-install.sh"] => Rule {
            why: "Mac app script",
            mac: true,
            app: true,
            ..Rule::default()
        },
        ["scripts", ..] => Rule {
            why: "script",
            app: true,
            ..Rule::default()
        },
        ["Cargo.toml" | "Cargo.lock" | "rust-toolchain.toml"] => Rule {
            why: "dependencies or toolchain: all window tests",
            mac: true,
            app: true,
            licenses: true,
            all_windows: true,
            ..Rule::default()
        },
        ["tests", "support", ..] | ["crates", "shell", "tests", "support", ..] => Rule {
            why: "shared test support: all window tests",
            mac: true,
            all_windows: true,
            ..Rule::default()
        },
        ["fixtures", ..] => Rule {
            why: "test pages",
            windows: vec![FIXTURE_USERS],
            ..Rule::default()
        },
        ["crates", krate, "tests", rest @ ..] => test_rule(krate, rest, programs),
        ["crates", krate, rest @ ..] => {
            let mut rule = crate_rule(krate, rest);
            rule.licenses |= rest == ["Cargo.toml"];
            rule
        }
        ["bench", ..] => Rule {
            why: "bench",
            app: true,
            ..Rule::default()
        },
        _ => unknown(),
    }
}

fn unknown() -> Rule {
    Rule {
        why: "unknown path: the wider set",
        mac: true,
        app: true,
        licenses: true,
        all_windows: true,
        ..Rule::default()
    }
}

fn test_rule(krate: &str, rest: &[&str], programs: &[Program]) -> Rule {
    let own = programs.iter().find(|p| {
        p.krate == krate
            && match rest {
                ["native", file] => file.strip_suffix(".rs") == Some(&p.name),
                [first, ..] => first.strip_suffix(".rs").unwrap_or(first) == p.name,
                [] => false,
            }
    });
    match own {
        Some(program) => Rule {
            why: "window test",
            mac: true,
            program: Some(program.name.clone()),
            ..Rule::default()
        },
        None if rest.first() == Some(&"native") => Rule {
            why: "window test support: all window tests",
            mac: true,
            all_windows: true,
            ..Rule::default()
        },
        None => Rule {
            why: "test",
            ..Rule::default()
        },
    }
}

fn crate_rule(krate: &str, rest: &[&str]) -> Rule {
    let file = match rest {
        ["src", file @ ..] => file.join("/"),
        _ => String::new(),
    };
    let app = Rule {
        app: true,
        ..Rule::default()
    };
    match krate {
        "engine-webkit" | "view" => Rule {
            why: "WebKit and native views: every risky area",
            mac: true,
            windows: RISKY.to_vec(),
            ..app
        },
        "shell" => {
            let windows = source_windows(&format!("shell/{file}"));
            Rule {
                why: if windows.is_empty() {
                    "Mac app, no risky area"
                } else {
                    "Mac app, risky area"
                },
                mac: true,
                windows,
                ..app
            }
        }
        // The view draws the cursor over the page, where input goes.
        "cursor" => Rule {
            why: "agent cursor: input and hosting",
            mac: true,
            windows: vec![INPUT, SEPARATION, HOSTING],
            ..app
        },
        "avatar" => Rule {
            why: "avatar, drawn by the Mac app",
            mac: true,
            ..app
        },
        "import" => Rule {
            why: "browser import: logins",
            windows: RISKY.to_vec(),
            ..app
        },
        "engine-chromium" | "engine-firefox" | "mcp" | "cli" => Rule {
            why: "no native area",
            ..app
        },
        "engine" | "engine-hosted" | "protocol" | "sdk" | "service" => {
            let windows = source_windows(&format!("{krate}/{file}"));
            Rule {
                why: if windows.is_empty() {
                    "shared crate, no native area"
                } else {
                    "shared crate the Mac app builds on"
                },
                windows,
                ..app
            }
        }
        _ => unknown(),
    }
}

fn source_windows(source: &str) -> Vec<&'static [&'static str]> {
    if NO_AREA.split_whitespace().any(|f| f == source) || source.starts_with("service/site_brief/")
    {
        return Vec::new();
    }
    let asserting: Vec<&str> = ASSERTS
        .iter()
        .filter(|(_, files)| files.split_whitespace().any(|f| f == source))
        .map(|(program, _)| *program)
        .collect();
    let areas: Vec<_> = RISKY
        .iter()
        .copied()
        .filter(|area| area.iter().any(|p| asserting.contains(p)))
        .collect();
    if areas.is_empty() {
        RISKY.to_vec()
    } else {
        areas
    }
}

#[derive(Debug, Default)]
pub struct Plan {
    /// Each changed path and the rule it matched.
    pub files: Vec<(String, &'static str)>,
    pub mac: bool,
    /// A changed file has Linux-only code.
    pub linux: bool,
    pub app: bool,
    pub licenses: bool,
    pub checker: bool,
    pub windows: BTreeSet<String>,
}

impl Plan {
    /// Where the person tries the change.
    pub fn affected(&self) -> &'static str {
        match (self.mac, self.linux) {
            (true, true) => "on macOS and Linux",
            (true, false) => "on macOS",
            (false, true) => "on Linux",
            (false, false) => "on the OS the change affects",
        }
    }
}

pub fn plan(changes: &[Change], programs: &[Program]) -> Plan {
    let mut plan = Plan::default();
    for change in changes {
        let rule = rule(&change.path, programs);
        plan.mac |= rule.mac || change.mac_gated;
        plan.linux |= change.linux_gated;
        plan.app |= rule.app;
        plan.licenses |= rule.licenses;
        plan.checker |= rule.checker;
        let listed: BTreeSet<&str> = rule.windows.concat().into_iter().collect();
        plan.windows.extend(
            programs
                .iter()
                .filter(|p| rule.all_windows || listed.contains(p.name.as_str()))
                .map(|p| p.name.clone()),
        );
        plan.windows.extend(rule.program);
        plan.files.push((change.path.clone(), rule.why));
    }
    plan
}

/// `std::env::consts` of the machine that runs the checks.
#[derive(Debug, Clone, Copy)]
pub struct Host {
    pub os: &'static str,
    pub arch: &'static str,
}

#[derive(Debug)]
pub struct Check {
    pub id: &'static str,
    pub commands: Vec<Vec<String>>,
    /// Where to run it, when this host cannot.
    pub elsewhere: Option<&'static str>,
}

fn check(id: &'static str, elsewhere: Option<&'static str>, commands: &[&str]) -> Check {
    Check {
        id,
        elsewhere,
        commands: commands
            .iter()
            .map(|c| c.split(' ').map(str::to_owned).collect())
            .collect(),
    }
}

const FMT: &str = "cargo fmt --all --check";
const CLIPPY: &str = "cargo clippy --all-targets --locked -- -D warnings";
/// `--all-targets` skips `test = false` targets, so the window programs are
/// linted by name. The shell never sees the `*`, so it needs no quotes here.
const CLIPPY_TESTS: &str = "cargo clippy --locked --test * -- -D warnings";
const TEST: &str = "cargo test --locked";

pub fn window_tests<'a>(programs: impl IntoIterator<Item = &'a String>, host: Host) -> Check {
    let mut command: Vec<String> = ["cargo", "test", "--locked", "--no-fail-fast"]
        .map(str::to_owned)
        .into();
    for program in programs {
        command.extend(["--test".to_owned(), program.clone()]);
    }
    Check {
        id: "window",
        commands: vec![command],
        elsewhere: (host.os != "macos").then_some("a Mac"),
    }
}

/// The checks `plan` needs, marked with where to run the ones `host` cannot.
pub fn checks(plan: &Plan, host: Host) -> Vec<Check> {
    if plan.files.is_empty() {
        return Vec::new();
    }
    // The SDK and the service use Unix sockets.
    let unix = (host.os == "windows").then_some("Linux or macOS (CI runs it on Linux)");
    let mut checks = vec![
        check("fmt", None, &[FMT]),
        check("lint", unix, &[CLIPPY, CLIPPY_TESTS]),
        check("test", unix, &[TEST]),
    ];
    // On a Mac, `lint` and `test` already cover the macOS code.
    if plan.mac && host.os != "macos" {
        checks.push(check("macos", Some("a Mac"), &[CLIPPY, CLIPPY_TESTS, TEST]));
    }
    if plan.linux && host.os != "linux" {
        checks.push(check("linux", Some("Linux; CI runs it"), &[CLIPPY, TEST]));
    }
    if plan.checker {
        checks.push(check(
            "rules",
            None,
            &[
                "cargo fmt --manifest-path scripts/check/Cargo.toml --check",
                "cargo clippy --manifest-path scripts/check/Cargo.toml --all-targets --locked -- -D warnings",
                "cargo test --manifest-path scripts/check/Cargo.toml --locked",
            ],
        ));
    }
    if plan.licenses {
        // The pinned cargo-deny builds `scripts/licenses.sh` knows.
        let runs = matches!(
            (host.os, host.arch),
            ("linux", "x86_64" | "aarch64") | ("macos", "aarch64")
        );
        checks.push(check(
            "licences",
            (!runs).then_some("Linux or an Apple silicon Mac (CI runs it)"),
            &["scripts/licenses.sh check"],
        ));
    }
    if !plan.windows.is_empty() {
        checks.push(window_tests(&plan.windows, host));
    }
    checks
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    const MAC: Host = Host {
        os: "macos",
        arch: "aarch64",
    };
    const LINUX: Host = Host {
        os: "linux",
        arch: "x86_64",
    };
    const WINDOWS: Host = Host {
        os: "windows",
        arch: "x86_64",
    };

    fn programs() -> Vec<Program> {
        crate::programs(&crate::repo(Path::new(".")).unwrap()).unwrap()
    }

    fn plan_for(paths: &[&str]) -> Plan {
        let changes: Vec<Change> = paths
            .iter()
            .map(|path| Change {
                path: (*path).to_owned(),
                mac_gated: false,
                linux_gated: false,
            })
            .collect();
        plan(&changes, &programs())
    }

    fn windows(paths: &[&str]) -> Vec<String> {
        plan_for(paths).windows.into_iter().collect()
    }

    fn all() -> Vec<String> {
        let mut names: Vec<String> = programs().into_iter().map(|p| p.name).collect();
        names.sort();
        names
    }

    /// `id`s of the checks `host` runs and of those it must send elsewhere.
    fn split(plan: &Plan, host: Host) -> (Vec<&'static str>, Vec<&'static str>) {
        let (here, away): (Vec<_>, Vec<_>) = checks(plan, host)
            .into_iter()
            .partition(|c| c.elsewhere.is_none());
        (
            here.into_iter().map(|c| c.id).collect(),
            away.into_iter().map(|c| c.id).collect(),
        )
    }

    #[test]
    fn docs_need_only_the_checks_of_any_change() {
        let plan = plan_for(&["README.md", "docs/releases.md", "crates/shell/README.md"]);
        assert!(!plan.app && !plan.mac && !plan.licenses);
        assert_eq!(split(&plan, MAC), (vec!["fmt", "lint", "test"], vec![]));
    }

    #[test]
    fn a_chromium_change_runs_the_service_and_no_window_test() {
        let plan = plan_for(&["crates/engine-chromium/src/lib.rs"]);
        assert!(plan.app && plan.windows.is_empty());
        assert_eq!(split(&plan, LINUX), (vec!["fmt", "lint", "test"], vec![]));
    }

    #[test]
    fn a_shell_change_runs_its_areas_window_tests() {
        assert_eq!(
            windows(&["crates/shell/src/macos/settings/passwords.rs"]),
            ["login_fill", "passwords"]
        );
        assert!(windows(&["crates/shell/src/macos/theme.rs"]).is_empty());
        let risky = windows(&["crates/shell/src/macos.rs"]);
        assert_eq!(risky.len(), 11);
        assert_eq!(windows(&["crates/shell/src/new_file.rs"]), risky);
        assert_eq!(windows(&["crates/engine-webkit/src/page.rs"]), risky);
        assert_eq!(windows(&["crates/protocol/src/lib.rs"]), risky);
        assert!(plan_for(&["crates/shell/src/macos/theme.rs"]).mac);
    }

    #[test]
    fn a_file_runs_every_program_that_asserts_it() {
        for (path, program) in [
            ("crates/shell/src/macos/settings.rs", "passwords"),
            ("crates/shell/src/macos/settings.rs", "profile_store"),
            ("crates/shell/src/settings.rs", "page_view"),
            ("crates/shell/src/macos/save_offer.rs", "page_view"),
            ("crates/shell/src/macos/pairing.rs", "login_fill"),
            ("crates/shell/src/macos/watch.rs", "sessions"),
            ("crates/shell/src/macos/menu_bar.rs", "spaces"),
            ("crates/shell/src/macos/notify.rs", "sessions"),
            ("crates/shell/src/macos/last_look.rs", "tab_sleep"),
            ("crates/service/src/journal.rs", "login_fill"),
            ("crates/service/src/history.rs", "embedded_view"),
            ("crates/service/src/marks.rs", "sessions"),
            ("crates/protocol/src/settings.rs", "page_view"),
            ("crates/import/src/lib.rs", "profile_store"),
            ("crates/cursor/src/lib.rs", "sessions"),
        ] {
            assert!(
                windows(&[path]).iter().any(|p| p == program),
                "{path} does not run {program}"
            );
        }
    }

    #[test]
    fn the_mapping_names_real_files_and_every_risky_program() {
        for program in RISKY.concat() {
            assert!(ASSERTS.iter().any(|(p, _)| *p == program), "{program}");
        }
        let crates = crate::repo(Path::new(".")).unwrap().join("crates");
        let asserted = ASSERTS.iter().flat_map(|(_, f)| f.split_whitespace());
        for source in asserted.chain(NO_AREA.split_whitespace()) {
            let (krate, file) = source.split_once('/').unwrap();
            assert!(
                crates.join(krate).join("src").join(file).is_file(),
                "{source}"
            );
        }
        for (program, files) in ASSERTS {
            for source in files.split_whitespace() {
                let (krate, file) = source.split_once('/').unwrap();
                let path = format!("crates/{krate}/src/{file}");
                assert!(windows(&[&path]).iter().any(|p| p == program), "{path}");
                assert!(!NO_AREA.split_whitespace().any(|f| f == source), "{source}");
            }
        }
    }

    #[test]
    fn linux_only_code_changed_on_a_mac_is_still_required_on_linux() {
        let change = Change {
            path: "crates/sdk/src/unit.rs".to_owned(),
            mac_gated: true,
            linux_gated: true,
        };
        let plan = plan(&[change], &programs());
        assert_eq!(split(&plan, MAC).1, ["linux"]);
        assert_eq!(split(&plan, LINUX).1, ["macos"]);
        assert_eq!(plan.affected(), "on macOS and Linux");
    }

    #[test]
    fn a_window_tests_own_source_runs_that_program() {
        for path in [
            "crates/shell/tests/menu_bar.rs",
            "crates/shell/tests/native/menu_bar.rs",
        ] {
            assert_eq!(windows(&[path]), ["menu_bar"]);
        }
        assert_eq!(
            windows(&["crates/engine-webkit/tests/native_fixtures/drag.rs"]),
            ["native_fixtures"]
        );
        // The service's test of the same name needs no window.
        assert!(windows(&["crates/service/tests/spaces.rs"]).is_empty());
        assert_eq!(windows(&["tests/support/window_lock.rs"]), all());
    }

    #[test]
    fn unknown_paths_and_dependencies_get_the_wider_set() {
        for path in [
            "new-thing/file.txt",
            "crates/new-crate/src/lib.rs",
            "Cargo.lock",
        ] {
            let plan = plan_for(&[path]);
            assert!(plan.mac && plan.app && plan.licenses, "{path}");
            assert_eq!(windows(&[path]), all(), "{path}");
        }
    }

    #[test]
    fn deletions_and_both_ends_of_a_rename_count() {
        // A deleted file of a risky area, and a file renamed into the docs.
        let plan = plan_for(&[
            "crates/shell/src/macos/settings/passwords.rs",
            "crates/shell/NOTES.md",
        ]);
        assert_eq!(
            plan.windows.into_iter().collect::<Vec<_>>(),
            ["login_fill", "passwords"]
        );
        // A deleted window program names no `--test` that no longer exists.
        assert!(windows(&["crates/shell/tests/gone.rs"]).is_empty());
    }

    #[test]
    fn macos_gated_code_outside_the_mac_crates_needs_a_mac() {
        let change = Change {
            path: "crates/engine-chromium/src/stats.rs".to_owned(),
            mac_gated: true,
            linux_gated: false,
        };
        let plan = plan(&[change], &programs());
        assert_eq!(
            split(&plan, LINUX),
            (vec!["fmt", "lint", "test"], vec!["macos"])
        );
        assert_eq!(split(&plan, MAC), (vec!["fmt", "lint", "test"], vec![]));
    }

    #[test]
    fn each_host_names_what_it_cannot_run() {
        let plan = plan_for(&["Cargo.lock"]);
        assert_eq!(
            split(&plan, MAC),
            (vec!["fmt", "lint", "test", "licences", "window"], vec![])
        );
        assert_eq!(
            split(&plan, LINUX),
            (
                vec!["fmt", "lint", "test", "licences"],
                vec!["macos", "window"]
            )
        );
        assert_eq!(
            split(&plan, WINDOWS),
            (
                vec!["fmt"],
                vec!["lint", "test", "macos", "licences", "window"]
            )
        );
        let intel = Host {
            os: "macos",
            arch: "x86_64",
        };
        assert_eq!(split(&plan, intel).1, ["licences"]);
    }

    #[test]
    fn no_change_needs_no_check() {
        assert!(checks(&plan_for(&[]), MAC).is_empty());
    }

    #[test]
    fn every_area_names_a_program_that_exists() {
        let all = all();
        for name in RISKY.concat().iter().chain(FIXTURE_USERS) {
            assert!(all.iter().any(|p| p == name), "{name}");
        }
    }
}
