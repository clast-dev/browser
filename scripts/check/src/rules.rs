//! Which checks a changed file needs, and which of them a host can run.
//! Only a risky area's own files select window programs. Shared files and
//! unknown paths get format, lint, tests and a run of the real app; the daily
//! run of every window program covers what they break natively.

use std::collections::BTreeSet;

/// A risky native area, the window programs that exercise it and its own
/// source files, as `crate/path under src`. A file that many features edit
/// (`lib.rs`, `shell/macos.rs`, `view/hosted.rs`) belongs to no row.
const AREAS: &[(&str, &[&str], &str)] = &[
    // Saved logins in Keychain and the Passwords section need no window:
    // plain `cargo test` covers them.
    (
        "logins and passwords: save and fill offers",
        &["native_fixtures", "page_view"],
        "engine-webkit/sign_in.rs engine-webkit/sign_in_bridge.js shell/macos/fill_offer.rs \
         shell/macos/save_offer.rs",
    ),
    (
        "logins and passwords: an agent's fill",
        &["login_fill"],
        // `pairing.rs` and `site_signin.rs` forward the username the person
        // picked in the prompt.
        "engine/passwords.rs engine-webkit/passwords.rs service/signin.rs \
         shell/macos/pairing.rs shell/macos/site_signin.rs shell/ui/pairing.rs",
    ),
    (
        "session and space separation: profile stores",
        &["profile_store"],
        "engine-hosted/cookies.rs engine-webkit/cookies.rs service/profile.rs service/signin.rs \
         shell/macos/import_keychain.rs shell/macos/profile.rs shell/macos/settings/import.rs \
         shell/macos/site_import.rs shell/macos/site_signin.rs",
    ),
    (
        "session and space separation: sessions and spaces",
        &["sessions", "spaces"],
        "service/sessions.rs service/spaces.rs shell/sessions.rs shell/macos/sessions.rs \
         shell/macos/show.rs shell/ui/sessions.rs",
    ),
    (
        "session and space separation: spaces in the app",
        &["engine_host"],
        "service/spaces.rs",
    ),
    (
        "parallel input",
        &["embedded_view", "native_fixtures"],
        "engine/keys.rs engine-hosted/pointer.rs engine-webkit/drag.rs engine-webkit/keys.rs \
         engine-webkit/pointer.rs",
    ),
    // `native_fixtures` drives the engine without the service.
    (
        "parallel input: holds and takeover",
        &["embedded_view"],
        "service/holds.rs service/lease.rs",
    ),
    (
        "WebKit hosting",
        &["engine_host", "hidden_host"],
        "engine-webkit/backstage.rs engine-webkit/unthrottle.rs service/webkit_host.rs \
         shell/macos/engine_host.rs",
    ),
];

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

/// Lint and test on a Mac: Linux does not compile the code.
const MAC: u8 = 1;
/// Run the real app or service and try the change.
const APP: u8 = 2;
const LICENSES: u8 = 4;
const CHECKER: u8 = 8;
/// The file exists for macOS only, so the real app is tried there.
const MAC_ONLY: u8 = 16;
/// Lint and test on Linux: the window there differs from the Mac's.
const NOT_MAC: u8 = 32;

/// Why `path` needs its checks, which of the flags above it needs, and the
/// window programs it selects.
fn rule(path: &str, programs: &[Program]) -> (&'static str, u8, Vec<String>) {
    let parts: Vec<&str> = path.split('/').collect();
    let mut windows = Vec::new();
    let (why, needs) = match parts.as_slice() {
        // The Mac app embeds this file and installs it when an agent connects.
        ["skills", "clast-browser", "SKILL.md"] => ("installed agent skill", MAC | MAC_ONLY | APP),
        _ if path.ends_with(".md")
            || matches!(parts[0], "docs" | "LICENSE" | "NOTICE" | ".gitignore") =>
        {
            ("docs", 0)
        }
        [".github", ..] => ("CI and templates", 0),
        ["scripts", "check", ..] => ("the check command", CHECKER),
        ["scripts", "licenses.sh"] | ["deny.toml" | "about.toml" | "about.hbs"] => {
            ("licence policy", LICENSES)
        }
        ["scripts", "mac-app.sh" | "mac-app-install.sh"] => {
            ("Mac app script", MAC | MAC_ONLY | APP)
        }
        ["scripts", ..] => ("script", APP),
        ["bench", ..] => ("bench", APP),
        ["Cargo.toml" | "Cargo.lock" | "rust-toolchain.toml"] => {
            ("dependencies or toolchain", MAC | APP | LICENSES)
        }
        // Support that several window programs share runs one that includes
        // it: the smallest with the lock and the focus guard, the one that
        // loads most test pages, and the one with both shell helpers.
        ["tests", "support", "window_lock.rs" | "native_focus.rs"] => {
            windows.push("hidden_host".to_owned());
            ("window test support", MAC)
        }
        // WebKit runs them in `context_fixtures`, part of a Mac's plain tests.
        ["tests", "support", "inspect.rs" | "parity.rs"] => ("engine test support", MAC),
        ["fixtures", ..] => {
            windows.push("native_fixtures".to_owned());
            ("test pages", 0)
        }
        ["tests", "support", "build_daemon.rs"] | ["crates", "shell", "tests", "support", ..] => {
            windows.push("engine_host".to_owned());
            ("window test support", MAC)
        }
        ["tests", "support", ..] => ("test support", 0),
        ["crates", krate, "tests", rest @ ..] => {
            let own = programs.iter().find(|p| {
                p.krate == *krate
                    && match rest {
                        ["native", file] => file.strip_suffix(".rs") == Some(&p.name),
                        [first, ..] => first.strip_suffix(".rs").unwrap_or(first) == p.name,
                        [] => false,
                    }
            });
            windows.extend(own.map(|p| p.name.clone()));
            match own {
                Some(_) => ("window test", MAC),
                // Its tests need no window and no `target_os` line, and only
                // a Mac builds them.
                None if *krate == "engine-webkit" => ("test", MAC),
                None => ("test", 0),
            }
        }
        ["crates", krate, rest @ ..] => {
            let source = match rest {
                ["src", file @ ..] => format!("{krate}/{}", file.join("/")),
                _ => String::new(),
            };
            let areas = AREAS
                .iter()
                .filter(|(_, _, files)| files.split_whitespace().any(|f| f == source));
            let os = match *krate {
                "shell" if source.starts_with("shell/watch_window") => NOT_MAC,
                // Every system's window draws these screens.
                "shell" if source.starts_with("shell/ui/") => MAC | NOT_MAC,
                "avatar" | "cursor" | "engine-webkit" | "shell" | "view" => MAC | MAC_ONLY,
                "cli" | "engine" | "engine-chromium" | "engine-fake" | "engine-firefox"
                | "engine-hosted" | "import" | "mcp" | "os" | "protocol" | "sdk" | "service" => 0,
                // Builds everywhere, but the Mac shell is most of its callers.
                "kit" => MAC,
                _ => MAC | LICENSES,
            };
            let manifest = if rest == ["Cargo.toml"] { LICENSES } else { 0 };
            let why = areas.clone().next().map_or("no risky area", |area| area.0);
            windows.extend(areas.flat_map(|area| area.1).map(|p| (*p).to_owned()));
            (why, APP | os | manifest)
        }
        _ => ("unknown path", MAC | APP | LICENSES),
    };
    (why, needs, windows)
}

#[derive(Debug, Default)]
pub struct Plan {
    /// Each changed path and the rule it matched.
    pub files: Vec<(String, &'static str)>,
    pub mac: bool,
    /// A changed file has Linux-only code.
    pub linux: bool,
    pub app: bool,
    /// A changed file exists for macOS only.
    pub mac_only: bool,
    /// A changed file draws the window of Linux and Windows.
    pub other_window: bool,
    pub licenses: bool,
    pub checker: bool,
    pub windows: BTreeSet<String>,
}

impl Plan {
    /// Where the person tries the change: one OS, or two when it is in both
    /// windows. An OS gate inside a shared file names none, because the
    /// change may not touch the gated part.
    pub fn affected(&self) -> &'static str {
        match (self.mac_only, self.other_window) {
            (true, true) => "on macOS, and on Linux or Windows",
            (true, false) => "on macOS",
            (false, _) => "on any OS this affects (Linux is fine)",
        }
    }
}

pub fn plan(changes: &[Change], programs: &[Program]) -> Plan {
    let mut plan = Plan::default();
    for change in changes {
        let (why, needs, windows) = rule(&change.path, programs);
        plan.mac |= needs & MAC != 0 || change.mac_gated;
        plan.linux |= needs & NOT_MAC != 0 || change.linux_gated;
        plan.app |= needs & APP != 0;
        plan.mac_only |= needs & MAC_ONLY != 0;
        plan.other_window |= needs & NOT_MAC != 0;
        plan.licenses |= needs & LICENSES != 0;
        plan.checker |= needs & CHECKER != 0;
        // A program that no longer exists is no `--test` to name.
        let exists = |name: &String| programs.iter().any(|p| p.name == *name);
        plan.windows.extend(windows.into_iter().filter(exists));
        plan.files.push((change.path.clone(), why));
    }
    plan
}

/// `std::env::consts` of the machine that runs the checks, and whether it
/// has cargo-nextest.
#[derive(Debug, Clone, Copy)]
pub struct Host {
    pub os: &'static str,
    pub arch: &'static str,
    pub nextest: bool,
}

#[derive(Debug)]
pub struct Check {
    pub id: &'static str,
    pub commands: Vec<Vec<String>>,
    /// Where to run it, when this host cannot.
    pub elsewhere: Option<&'static str>,
}

fn words(command: &str) -> Vec<String> {
    command.split(' ').map(str::to_owned).collect()
}

fn check(id: &'static str, elsewhere: Option<&'static str>, commands: &[&str]) -> Check {
    Check {
        id,
        elsewhere,
        commands: commands.iter().map(|c| words(c)).collect(),
    }
}

const FMT: &str = "cargo fmt --all --check";
const CLIPPY: &str = "cargo clippy --all-targets --locked -- -D warnings";
const TEST: &str = "cargo test --locked";
/// The same tests with cargo-nextest, which runs test binaries side by side
/// (`.config/nextest.toml`). It cannot list doctests or the two binaries with
/// `harness = false` that `cargo test` runs, so Cargo runs those.
const NEXTEST_RUN: &str = "cargo nextest run --locked --no-fail-fast";
const EXTRA_TESTS: &str = "cargo test --locked --test site_cookies --test context_fixtures";
const NEXTEST: [&str; 3] = [NEXTEST_RUN, "cargo test --locked --doc", EXTRA_TESTS];

/// Only full suites need a workspace prebuild. Targeted tests and window
/// programs can build the daemon themselves if they need it.
pub fn workspace_suite(command: &[String]) -> bool {
    [TEST, NEXTEST_RUN]
        .iter()
        .any(|suite| command.iter().eq(suite.split_whitespace()))
}

/// Window programs already use the desktop lock. Only the headless suites
/// need admission, not doctests or the checker's own tests.
pub fn browser_suite(command: &[String]) -> bool {
    workspace_suite(command) || command.iter().eq(EXTRA_TESTS.split_whitespace())
}

/// The test commands for `host`.
fn tests(host: Host) -> Vec<Vec<String>> {
    if host.nextest {
        NEXTEST.iter().map(|c| words(c)).collect()
    } else {
        vec![words(TEST)]
    }
}

/// `--all-targets` skips `test = false` targets, so lint only the discovered
/// window programs by name instead of re-checking every integration test.
fn clippy_tests(programs: &[Program]) -> Option<Vec<String>> {
    if programs.is_empty() {
        return None;
    }
    let mut command: Vec<String> = ["cargo", "clippy", "--locked"].map(str::to_owned).into();
    for program in programs {
        command.extend(["--test".to_owned(), program.name.clone()]);
    }
    command.extend(["--", "-D", "warnings"].map(str::to_owned));
    Some(command)
}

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
pub fn checks(plan: &Plan, programs: &[Program], host: Host) -> Vec<Check> {
    if plan.files.is_empty() {
        return Vec::new();
    }
    // The SDK and the service use Unix sockets.
    let unix = (host.os == "windows").then_some("Linux or macOS (CI runs it on Linux)");
    let mut lint_commands = vec![words(CLIPPY)];
    if let Some(cmd) = clippy_tests(programs) {
        lint_commands.push(cmd);
    }
    let mut checks = vec![
        check("fmt", None, &[FMT]),
        Check {
            id: "lint",
            elsewhere: unix,
            commands: lint_commands.clone(),
        },
        Check {
            id: "test",
            elsewhere: unix,
            commands: tests(host),
        },
    ];
    // On a Mac, `lint` and `test` already cover the macOS code.
    if plan.mac && host.os != "macos" {
        let mut macos_commands = lint_commands;
        macos_commands.push(words(TEST));
        checks.push(Check {
            id: "macos",
            elsewhere: Some("a Mac, or with the macOS tests workflow"),
            commands: macos_commands,
        });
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

    fn host(os: &'static str, arch: &'static str) -> Host {
        Host {
            os,
            arch,
            nextest: false,
        }
    }
    const MAC_HOST: (&str, &str) = ("macos", "aarch64");
    const LINUX: (&str, &str) = ("linux", "x86_64");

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

    /// `id`s of the checks `host` runs and of those it must send elsewhere.
    fn split(
        plan: &Plan,
        on: (&'static str, &'static str),
    ) -> (Vec<&'static str>, Vec<&'static str>) {
        let (here, away): (Vec<_>, Vec<_>) = checks(plan, &programs(), host(on.0, on.1))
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
        assert_eq!(
            split(&plan, MAC_HOST),
            (vec!["fmt", "lint", "test"], vec![])
        );
    }

    #[test]
    fn the_skill_installed_by_the_shell_needs_app_proof() {
        let plan = plan_for(&["skills/clast-browser/SKILL.md"]);
        assert!(plan.app && plan.mac_only);
        assert_eq!(split(&plan, LINUX).1, ["macos"]);
    }

    #[test]
    fn shared_files_and_unknown_paths_select_no_window_program() {
        for path in [
            "crates/service/src/lib.rs",
            "crates/protocol/src/lib.rs",
            "crates/shell/src/macos.rs",
            "crates/shell/src/new_file.rs",
            "crates/engine-webkit/src/lib.rs",
            "crates/view/src/hosted.rs",
            "crates/shell/Cargo.toml",
            // They feed an area's program without being the area.
            "crates/engine-chromium/src/site_data.rs",
            "crates/shell/src/status.rs",
            "crates/engine/src/page_json.rs",
            "crates/service/src/traffic.rs",
        ] {
            let plan = plan_for(&[path]);
            assert!(plan.app && plan.windows.is_empty(), "{path}");
            assert_eq!(plan.mac, split(&plan, LINUX).1 == ["macos"], "{path}");
        }
        // The window of Linux and Windows is not tried on a Mac.
        for path in [
            "crates/shell/src/watch_window.rs",
            "crates/shell/src/watch_window/background/windows.rs",
        ] {
            let plan = plan_for(&[path]);
            assert!(plan.app && plan.linux && !plan.mac, "{path}");
            assert!(!plan.mac_only, "{path}");
        }
        let screens = plan_for(&["crates/shell/src/ui/theme.rs"]);
        assert!(screens.app && screens.mac && screens.linux && !screens.mac_only);
        for path in [
            "new-thing/file.txt",
            "crates/new-crate/src/lib.rs",
            "Cargo.lock",
        ] {
            let plan = plan_for(&[path]);
            assert!(plan.mac && plan.app && plan.licenses, "{path}");
            assert!(plan.windows.is_empty(), "{path}");
        }
        assert!(plan_for(&["crates/shell/src/macos.rs"]).mac);
        assert!(!plan_for(&["crates/service/src/lib.rs"]).mac);
    }

    #[test]
    fn an_areas_own_file_selects_the_programs_of_its_rows() {
        let known = programs();
        let crates = crate::repo(Path::new(".")).unwrap().join("crates");
        for (area, programs, files) in AREAS {
            assert!((1..=3).contains(&programs.len()), "{area}");
            for program in *programs {
                assert!(known.iter().any(|p| p.name == *program), "{program}");
            }
            for source in files.split_whitespace() {
                let (krate, file) = source.split_once('/').unwrap();
                assert!(
                    crates.join(krate).join("src").join(file).is_file(),
                    "{source}"
                );
                let mut expected: Vec<&str> = AREAS
                    .iter()
                    .filter(|row| row.2.split_whitespace().any(|f| f == source))
                    .flat_map(|row| row.1.iter().copied())
                    .collect();
                expected.sort_unstable();
                assert_eq!(windows(&[&format!("crates/{krate}/src/{file}")]), expected);
            }
        }
        // Windowless tests cover the Settings view and its Passwords section.
        assert_eq!(
            windows(&["crates/shell/src/macos/settings.rs"]),
            Vec::<String>::new()
        );
        assert_eq!(
            windows(&["crates/service/src/signin.rs"]),
            ["login_fill", "profile_store"]
        );
        for (path, expected) in [
            (
                "shell/src/macos/site_signin.rs",
                &["login_fill", "profile_store"][..],
            ),
            ("shell/src/macos/pairing.rs", &["login_fill"]),
            ("shell/src/ui/pairing.rs", &["login_fill"]),
            ("shell/src/macos/show.rs", &["sessions", "spaces"]),
            ("shell/src/ui/sessions.rs", &["sessions", "spaces"]),
            (
                "service/src/spaces.rs",
                &["engine_host", "sessions", "spaces"],
            ),
            ("service/src/lease.rs", &["embedded_view"]),
            ("service/src/holds.rs", &["embedded_view"]),
        ] {
            assert_eq!(windows(&[&format!("crates/{path}")]), expected, "{path}");
        }
    }

    #[test]
    fn only_a_file_of_one_os_names_the_os_to_try_it_on() {
        const ANY: &str = "on any OS this affects (Linux is fine)";
        for (path, place) in [
            ("crates/shell/src/macos.rs", "on macOS"),
            ("crates/engine-webkit/src/lib.rs", "on macOS"),
            ("crates/view/src/hosted.rs", "on macOS"),
            ("scripts/mac-app.sh", "on macOS"),
            ("crates/engine-chromium/src/lib.rs", ANY),
            ("Cargo.lock", ANY),
        ] {
            assert_eq!(plan_for(&[path]).affected(), place, "{path}");
        }
        let both = plan_for(&["crates/shell/src/macos.rs", "crates/shell/src/ui/theme.rs"]);
        assert_eq!(both.affected(), "on macOS, and on Linux or Windows");
    }

    #[test]
    fn linux_only_code_changed_on_a_mac_is_still_required_on_linux() {
        let change = Change {
            path: "crates/sdk/src/unit.rs".to_owned(),
            mac_gated: true,
            linux_gated: true,
        };
        let plan = plan(&[change], &programs());
        assert_eq!(split(&plan, MAC_HOST).1, ["linux"]);
        assert_eq!(split(&plan, LINUX).1, ["macos"]);
        assert_eq!(plan.affected(), "on any OS this affects (Linux is fine)");
    }

    #[test]
    fn a_window_test_and_its_support_run_one_program() {
        for (path, program) in [
            ("crates/shell/tests/menu_bar.rs", "menu_bar"),
            ("crates/shell/tests/native/menu_bar.rs", "menu_bar"),
            (
                "crates/engine-webkit/tests/native_fixtures/drag.rs",
                "native_fixtures",
            ),
            ("tests/support/window_lock.rs", "hidden_host"),
            ("fixtures/drag.html", "native_fixtures"),
            ("crates/shell/tests/support/daemon.rs", "engine_host"),
        ] {
            assert_eq!(windows(&[path]), [program], "{path}");
        }
        // The service's test of the same name and the lock's own test need no
        // window, and a deleted window program names no `--test` that no
        // longer exists.
        for path in [
            "crates/service/tests/integration/spaces.rs",
            "crates/service/tests/window_lock.rs",
            "crates/shell/tests/gone.rs",
            "tests/support/service_state.rs",
        ] {
            assert!(windows(&[path]).is_empty(), "{path}");
        }
        // WebKit's windowless tests and the support they include need no
        // window program, but still a Mac.
        for path in [
            "crates/engine-webkit/tests/context_fixtures/dialogs.rs",
            "tests/support/parity.rs",
            "tests/support/inspect.rs",
        ] {
            let plan = plan_for(&[path]);
            assert!(plan.windows.is_empty(), "{path}");
            assert_eq!(split(&plan, LINUX).1, ["macos"], "{path}");
        }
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
        assert_eq!(
            split(&plan, MAC_HOST),
            (vec!["fmt", "lint", "test"], vec![])
        );
    }

    #[test]
    fn the_macos_tests_workflow_stands_in_for_macos_and_never_for_window() {
        let plan = plan_for(&["crates/shell/src/macos/show.rs"]);
        let away: Vec<_> = checks(&plan, &programs(), host(LINUX.0, LINUX.1))
            .into_iter()
            .filter_map(|c| Some((c.id, c.elsewhere?)))
            .collect();
        assert_eq!(
            away,
            [
                ("macos", "a Mac, or with the macOS tests workflow"),
                ("window", "a Mac"),
            ]
        );
    }

    #[test]
    fn a_kit_change_needs_a_mac_without_an_os_gate() {
        let change = Change {
            path: "crates/kit/src/drive.rs".to_owned(),
            mac_gated: false,
            linux_gated: false,
        };
        let plan = plan(&[change], &programs());
        assert_eq!(split(&plan, LINUX).1, ["macos"]);
        assert!(!plan.mac_only);
    }

    #[test]
    fn each_host_names_what_it_cannot_run() {
        let plan = plan_for(&["Cargo.lock", "crates/service/src/holds.rs"]);
        assert_eq!(
            split(&plan, MAC_HOST),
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
            split(&plan, ("windows", "x86_64")),
            (
                vec!["fmt"],
                vec!["lint", "test", "macos", "licences", "window"]
            )
        );
        assert_eq!(split(&plan, ("macos", "x86_64")).1, ["licences"]);
    }

    #[test]
    fn no_change_needs_no_check() {
        assert!(checks(&plan_for(&[]), &programs(), host(MAC_HOST.0, MAC_HOST.1)).is_empty());
    }

    #[test]
    fn lint_narrows_clippy_tests_to_discovered_programs() {
        let plan = plan_for(&["crates/shell/src/macos.rs"]);
        let sample = vec![
            Program {
                krate: "service".to_owned(),
                name: "embedded_view".to_owned(),
            },
            Program {
                krate: "shell".to_owned(),
                name: "menu_bar".to_owned(),
            },
        ];
        let expected_tests: Vec<String> = [
            "cargo",
            "clippy",
            "--locked",
            "--test",
            "embedded_view",
            "--test",
            "menu_bar",
            "--",
            "-D",
            "warnings",
        ]
        .map(str::to_owned)
        .into();

        let with_programs = checks(&plan, &sample, host(LINUX.0, LINUX.1));
        let lint = with_programs.iter().find(|c| c.id == "lint").unwrap();
        assert_eq!(lint.commands, vec![words(CLIPPY), expected_tests.clone()]);
        let macos = with_programs.iter().find(|c| c.id == "macos").unwrap();
        assert_eq!(
            macos.commands,
            vec![words(CLIPPY), expected_tests, words(TEST)]
        );

        let without_programs = checks(&plan, &[], host(LINUX.0, LINUX.1));
        let lint = without_programs.iter().find(|c| c.id == "lint").unwrap();
        assert_eq!(lint.commands, vec![words(CLIPPY)]);
        let macos = without_programs.iter().find(|c| c.id == "macos").unwrap();
        assert_eq!(macos.commands, vec![words(CLIPPY), words(TEST)]);
    }

    #[test]
    fn only_full_suites_prebuild_the_workspace() {
        assert!(workspace_suite(&words(TEST)));
        assert!(workspace_suite(&words(NEXTEST_RUN)));
        for targeted in [
            EXTRA_TESTS,
            "cargo test --locked --doc",
            "cargo test --locked --test page_view",
        ] {
            assert!(!workspace_suite(&words(targeted)));
        }
    }

    /// Nextest replaces `cargo test` only where it runs; a check for another
    /// host keeps the command every host has.
    #[test]
    fn nextest_runs_the_tests_here_and_cargo_test_elsewhere() {
        let plan = plan_for(&["crates/shell/src/macos.rs"]);
        let here = Host {
            nextest: true,
            ..host(LINUX.0, LINUX.1)
        };
        let checks = checks(&plan, &[], here);
        let test = checks.iter().find(|c| c.id == "test").unwrap();
        let expected: Vec<Vec<String>> = NEXTEST.iter().map(|c| words(c)).collect();
        assert_eq!(test.commands, expected);
        let macos = checks.iter().find(|c| c.id == "macos").unwrap();
        assert_eq!(macos.commands.last(), Some(&words(TEST)));
    }
}
