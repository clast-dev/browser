//! Prints and runs the checks a change needs (AGENTS.md, "Gates"). The path
//! rules are in `rules.rs`; this file reads git and runs commands.

mod rules;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use rules::{Change, Check, Host, Program};

const HELP: &str = "\
Prints the checks the current change needs and runs the ones this host can.
The change is every file that differs from the merge base with --base,
including staged, uncommitted and untracked files. The repository is the one
you run it in.

Usage:
  cargo run -q --manifest-path scripts/check/Cargo.toml -- [options]
  cargo run -q --manifest-path scripts/check/Cargo.toml -- window [program...] [--print]

Options:
  --base <ref>  Compare with this branch or commit (default: origin/main)
  --print       Print the checks and run nothing
  --help        Show this help

When browser-gate is on PATH it admits browser suites with `run --`.
Without nextest, the suite defaults to two test threads (RUST_TEST_THREADS).
In linked Git worktrees checks default to CARGO_INCREMENTAL=0 to avoid a
second compiler cache per checkout. Set CARGO_INCREMENTAL=1 to opt back in.

Only a risky area's own files select window tests (the table in
scripts/check/src/rules.rs); a shared file or an unknown path does not, and
the daily run of all of them covers it. window runs them, all or the named
programs: name the ones for a risk you know that the paths miss. They need a
Mac and take the desktop in turns. A test of another crate with the same name
as a program runs too.

Exit status:
  0  every automated check passed (or --print)
  1  a check failed, or a test file is UNLISTED: a .rs file in a test
     program directory (crates/<crate>/tests/<dir>/ with a main.rs) that
     main.rs has no `mod` line for, which Cargo never compiles
  2  wrong arguments, not this repository, or git could not read the change
  3  nothing failed, but a required check could not run on this host

A \"manual\" line is yours to do. This command never marks it as passed, and a
run ends by repeating it as OPEN, at exit 0 too.

Examples:
  cargo run -q --manifest-path scripts/check/Cargo.toml -- --print
  cargo run -q --manifest-path scripts/check/Cargo.toml
  cargo run -q --manifest-path scripts/check/Cargo.toml -- --base HEAD~1
  cargo run -q --manifest-path scripts/check/Cargo.toml -- window
  cargo run -q --manifest-path scripts/check/Cargo.toml -- window page_view
";

/// Printed with every list of checks: the paths select window programs only
/// for a risky area's own files.
const MORE: &str = "  more       know a risk the paths miss? Add window programs by name on a Mac:
             cargo run -q --manifest-path scripts/check/Cargo.toml -- window <program>...
             The daily run of all window programs covers the rest.";

/// The checkout `from` is in. The one this binary was built from may differ.
fn repo(from: &Path) -> Result<PathBuf, String> {
    // Only git's newline goes: a directory's name may end in a space.
    let top = git(from, &["rev-parse", "--show-toplevel"])?;
    let top = PathBuf::from(top.strip_suffix('\n').unwrap_or(&top));
    let manifest = std::fs::read_to_string(top.join("scripts/check/Cargo.toml"));
    if manifest.is_ok_and(|m| m.contains("name = \"clast-browser-check\"")) {
        Ok(top)
    } else {
        Err(format!(
            "{} is not the clast browser repository",
            top.display()
        ))
    }
}

/// Whether a test's source names `window_lock::acquire`, called or passed on.
/// `acquire_at` takes another lock file and needs no window.
fn takes_desktop(source: &str) -> bool {
    let mut after = source.split("window_lock::acquire").skip(1);
    after.any(|rest| !rest.starts_with(|c: char| c == '_' || c.is_alphanumeric()))
}

/// The test programs that take the desktop lock.
fn programs(repo: &Path) -> std::io::Result<Vec<Program>> {
    let mut programs = Vec::new();
    for krate in std::fs::read_dir(repo.join("crates"))? {
        let krate = krate?;
        let Ok(tests) = std::fs::read_dir(krate.path().join("tests")) else {
            continue;
        };
        for test in tests {
            let path = test?.path();
            if path.extension().is_some_and(|e| e == "rs")
                && takes_desktop(&std::fs::read_to_string(&path)?)
            {
                programs.push(Program {
                    krate: krate.file_name().to_string_lossy().into_owned(),
                    name: path.file_stem().unwrap().to_string_lossy().into_owned(),
                });
            }
        }
    }
    programs.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(programs)
}

/// The modules `main` declares with a plain `mod name;` line.
fn declared_mods(main: &str) -> BTreeSet<&str> {
    main.lines()
        .filter_map(|line| {
            // A trailing `// comment` does not change the declaration.
            let line = line.split("//").next().unwrap_or("").trim();
            let line = line
                .strip_prefix("pub(crate) ")
                .or_else(|| line.strip_prefix("pub "))
                .unwrap_or(line);
            line.strip_prefix("mod ")?.strip_suffix(';').map(str::trim)
        })
        .collect()
}

/// Files of a test program directory (a `tests/<dir>/` with a `main.rs`)
/// that its `main.rs` has no `mod` line for. Cargo neither builds nor runs
/// them. Each entry is the file and the `main.rs` to edit.
fn unlisted_test_files(repo: &Path) -> std::io::Result<Vec<(PathBuf, PathBuf)>> {
    let mut unlisted = Vec::new();
    for krate in std::fs::read_dir(repo.join("crates"))? {
        let Ok(tests) = std::fs::read_dir(krate?.path().join("tests")) else {
            continue;
        };
        for dir in tests {
            let dir = dir?.path();
            let main = dir.join("main.rs");
            let Ok(source) = std::fs::read_to_string(&main) else {
                continue;
            };
            let declared = declared_mods(&source);
            for file in std::fs::read_dir(&dir)? {
                let path = file?.path();
                let stem = path.file_stem().unwrap().to_string_lossy().into_owned();
                // A module is `name.rs` or `name/mod.rs`.
                let module = if path.is_dir() {
                    path.join("mod.rs").is_file()
                } else {
                    path.extension().is_some_and(|e| e == "rs") && stem != "main"
                };
                if module && !declared.contains(stem.as_str()) {
                    let file = path.strip_prefix(repo).unwrap_or(&path).to_owned();
                    let main = main.strip_prefix(repo).unwrap_or(&main).to_owned();
                    unlisted.push((file, main));
                }
            }
        }
    }
    unlisted.sort();
    Ok(unlisted)
}

fn git(repo: &Path, args: &[&str]) -> Result<String, String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .map_err(|e| format!("cannot run git: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Every path that differs between the merge base with `base` and the working
/// tree or the index, plus untracked files. Without rename detection, a rename is a
/// deleted and an added path, so both ends count.
fn changes(repo: &Path, base: &str) -> Result<Vec<Change>, String> {
    let from = git(repo, &["merge-base", base, "HEAD"]).map_err(|e| {
        format!(
            "no merge base with `{base}`: {e}\nFetch it, or name another base:\n  \
             cargo run -q --manifest-path scripts/check/Cargo.toml -- --base HEAD~1"
        )
    })?;
    let from = from.trim();
    let diff = git(repo, &["diff", "--no-renames", "--name-only", "-z", from])?;
    let staged = git(
        repo,
        &[
            "diff",
            "--cached",
            "--no-renames",
            "--name-only",
            "-z",
            from,
        ],
    )?;
    let untracked = git(repo, &["ls-files", "--others", "--exclude-standard", "-z"])?;
    let paths: BTreeSet<&str> = [&diff, &staged, &untracked]
        .into_iter()
        .flat_map(|list| list.split('\0'))
        .filter(|p| !p.is_empty())
        .collect();
    Ok(paths
        .into_iter()
        .map(|path| {
            // The file in the working tree, the index and the base.
            let mut texts = Vec::new();
            if path.ends_with(".rs") && !path.starts_with("scripts/") {
                texts.extend(std::fs::read_to_string(repo.join(path)).ok());
                for rev in ["", from] {
                    texts.extend(git(repo, &["show", &format!("{rev}:{path}")]).ok());
                }
            }
            let has = |gate: &str| texts.iter().any(|t| t.contains(gate));
            Change {
                path: path.to_owned(),
                mac_gated: has("target_os = \"macos\""),
                linux_gated: has("target_os = \"linux\"") || has("not(target_os = \"macos\")"),
            }
        })
        .collect())
}

fn shown(command: &[String]) -> String {
    command
        .iter()
        .map(|a| {
            if a == "*" {
                "'*'".to_owned()
            } else {
                a.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn print(checks: &[Check]) {
    for check in checks {
        for command in &check.commands {
            match check.elsewhere {
                None => println!("  run        {:<9} {}", check.id, shown(command)),
                Some(place) => println!(
                    "  elsewhere  {:<9} {}  (run on {place})",
                    check.id,
                    shown(command)
                ),
            }
        }
    }
}

fn browser_gate() -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(format!("browser-gate{}", std::env::consts::EXE_SUFFIX)))
        .find(|path| {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                path.metadata()
                    .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            }
            #[cfg(not(unix))]
            path.is_file()
        })
}

fn check_command(repo: &Path, command: &[String], gate: Option<&Path>) -> Command {
    let suite = rules::browser_suite(command);
    let mut child = if let Some(gate) = gate.filter(|_| suite) {
        let mut child = Command::new(gate);
        child.args(["run", "--"]).arg(&command[0]);
        child
    } else if command[0].ends_with(".sh") {
        Command::new(repo.join(&command[0]))
    } else {
        Command::new(&command[0])
    };
    if suite && command[1] == "test" && std::env::var_os("RUST_TEST_THREADS").is_none() {
        child.env("RUST_TEST_THREADS", "2");
    }
    child.args(&command[1..]).current_dir(repo);
    check_env(repo, &mut child);
    child
}

/// Runs one command in the repository. `Err` means it could not start.
fn run(repo: &Path, command: &[String]) -> std::io::Result<bool> {
    eprintln!("==> {}", shown(command));
    let gate = browser_gate();
    let mut child = check_command(repo, command, gate.as_deref());
    // Nextest runs every test in its own process, so each would build the
    // daemon (`tests/support/build_daemon.rs`). Build it once, the way the
    // tests do, and hand every test the path Cargo reports.
    if command.starts_with(&["cargo".to_owned(), "nextest".to_owned()])
        && std::env::var_os("CLAST_TEST_DAEMON_BIN").is_none()
    {
        match build_daemon(repo) {
            Ok(daemon) => child.env("CLAST_TEST_DAEMON_BIN", daemon),
            Err(e) => {
                eprintln!("daemon build failed: {e}");
                return Ok(false);
            }
        };
    }
    let status = child.status()?;
    if status.code() == Some(3) && gate.is_some() && rules::browser_suite(command) {
        return Err(std::io::Error::other(
            "browser-gate did not admit the suite",
        ));
    }
    Ok(status.success())
}

/// `cargo run` describes this package in the environment; a build started
/// from here would see it and rebuild what reads it (`ring` does).
fn check_env(repo: &Path, command: &mut Command) {
    // Both the daemon build and the tests must agree on the build profile.
    if std::env::var_os("CARGO_INCREMENTAL").is_none()
        && repo.join(".git").is_file()
        && git(repo, &["rev-parse", "--git-path", "commondir"])
            .is_ok_and(|path| repo.join(path.trim_end()).is_file())
    {
        command.env("CARGO_INCREMENTAL", "0");
    }
    for (name, _) in std::env::vars_os() {
        let name = name.to_string_lossy().into_owned();
        if name.starts_with("CARGO_PKG_") || name.starts_with("CARGO_MANIFEST_") {
            command.env_remove(name);
        }
    }
}

/// Builds `clast-browserd` as `tests/support/build_daemon.rs` does and
/// returns the executable Cargo reports, wherever its configuration puts it.
fn build_daemon(repo: &Path) -> std::io::Result<PathBuf> {
    let mut cargo = Command::new("cargo");
    cargo.current_dir(repo).args([
        "build",
        "--locked",
        "-p",
        "clast-browser-service",
        "--bin",
        "clast-browserd",
        "--message-format=json-render-diagnostics",
    ]);
    check_env(repo, &mut cargo);
    let out = cargo.stderr(std::process::Stdio::inherit()).output()?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let path = stdout
        .lines()
        .filter(|line| line.contains("\"name\":\"clast-browserd\""))
        .find_map(|line| json_string(line, "executable"));
    match path {
        Some(path) if out.status.success() => Ok(PathBuf::from(path)),
        _ => Err(std::io::Error::other("cargo built no clast-browserd")),
    }
}

/// Whether `cargo nextest` is installed and reads `default-filter`
/// (`.config/nextest.toml`), which 0.9.77 introduced. Older ones would list
/// the `harness = false` binaries and fail.
fn nextest_usable() -> bool {
    let Ok(out) = Command::new("cargo")
        .args(["nextest", "--version"])
        .output()
    else {
        return false;
    };
    out.status.success() && nextest_supported(&String::from_utf8_lossy(&out.stdout))
}

/// Whether `cargo nextest --version` output names 0.9.77 or later.
fn nextest_supported(version: &str) -> bool {
    let Some(number) = version.split_whitespace().nth(1) else {
        return false;
    };
    let parts: Vec<u32> = number
        .split(['.', '-'])
        .take(3)
        .map_while(|p| p.parse().ok())
        .collect();
    parts.len() == 3 && (parts[0], parts[1], parts[2]) >= (0, 9, 77)
}

/// The string value of `key` in one line of JSON. Enough for paths: it
/// undoes `\\`, `\"`, `\t`, `\n`, `\r` and `\/`, but not `\u` escapes.
fn json_string(line: &str, key: &str) -> Option<String> {
    let rest = &line[line.find(&format!("\"{key}\":\""))? + key.len() + 4..];
    let mut value = String::new();
    let mut chars = rest.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Some(value),
            '\\' => value.push(match chars.next()? {
                't' => '\t',
                'n' => '\n',
                'r' => '\r',
                'b' => '\u{8}',
                'f' => '\u{c}',
                'u' => {
                    let hex: String = chars.by_ref().take(4).collect();
                    char::from_u32(u32::from_str_radix(&hex, 16).ok()?)?
                }
                c => c,
            }),
            c => value.push(c),
        }
    }
    None
}

/// Runs what this host can and reports the rest. `manual` is what stays open
/// whatever the checks say; `unlisted` fails the run for test files no
/// program compiles.
fn execute(repo: &Path, checks: &[Check], manual: Option<&str>, unlisted: bool) -> ExitCode {
    let (mut passed, mut failed, mut not_run) = (Vec::new(), Vec::new(), Vec::new());
    if unlisted {
        failed.push("test-files (UNLISTED above)".to_owned());
    }
    for check in checks {
        if let Some(place) = check.elsewhere {
            not_run.push(format!("{} (run on {place})", check.id));
            continue;
        }
        // Every command runs, so one report names every failure.
        let results: Vec<_> = check.commands.iter().map(|c| run(repo, c)).collect();
        if results.iter().any(|r| matches!(r, Ok(false))) {
            failed.push(check.id.to_owned());
        } else if let Some(Err(e)) = results.iter().find(|r| r.is_err()) {
            not_run.push(format!("{} (could not start: {e})", check.id));
        } else {
            passed.push(check.id.to_owned());
        }
    }
    println!();
    for (label, ids) in [
        ("passed", &passed),
        ("FAILED", &failed),
        ("NOT RUN, still required", &not_run),
    ] {
        if !ids.is_empty() {
            println!("{label}: {}", ids.join(", "));
        }
    }
    if let Some(manual) = manual {
        println!("OPEN, manual: {manual}");
        println!("A visible or behaviour change does not merge without it.");
    }
    if !failed.is_empty() {
        ExitCode::from(1)
    } else if !not_run.is_empty() {
        ExitCode::from(3)
    } else {
        ExitCode::SUCCESS
    }
}

struct Args {
    window: Option<Vec<String>>,
    base: String,
    print: bool,
}

fn parse(args: impl Iterator<Item = String>) -> Result<Option<Args>, String> {
    let mut parsed = Args {
        window: None,
        base: "origin/main".to_owned(),
        print: false,
    };
    let mut args = args.peekable();
    if args.next_if(|a| a == "window").is_some() {
        parsed.window = Some(Vec::new());
    }
    while let Some(arg) = args.next() {
        match (arg.as_str(), &mut parsed.window) {
            ("--help" | "-h", _) => return Ok(None),
            ("--print", _) => parsed.print = true,
            ("--base", None) => {
                parsed.base = args
                    .next()
                    .ok_or("--base needs a ref, e.g. --base HEAD~1")?;
            }
            (name, Some(names)) if !name.starts_with('-') => names.push(arg),
            _ => return Err(format!("unknown argument `{arg}`; see --help")),
        }
    }
    Ok(Some(parsed))
}

fn check_change(args: Args) -> Result<ExitCode, String> {
    let repo = repo(Path::new("."))?;
    let programs = programs(&repo).map_err(|e| format!("cannot read the tests: {e}"))?;
    let host = Host {
        os: std::env::consts::OS,
        arch: std::env::consts::ARCH,
        nextest: nextest_usable(),
    };
    let mut unlisted = Vec::new();
    let (checks, app) = if let Some(mut names) = args.window {
        let known: Vec<&String> = programs.iter().map(|p| &p.name).collect();
        if let Some(wrong) = names.iter().find(|n| !known.contains(n)) {
            let known: Vec<&str> = known.iter().map(|n| n.as_str()).collect();
            return Err(format!(
                "no window program `{wrong}`. Programs: {}",
                known.join(", ")
            ));
        }
        if names.is_empty() {
            names = known.into_iter().cloned().collect();
        }
        (vec![rules::window_tests(&names, host)], None)
    } else {
        let plan = rules::plan(&changes(&repo, &args.base)?, &programs);
        if plan.files.is_empty() {
            println!("No change against {}: nothing to check.", args.base);
            return Ok(ExitCode::SUCCESS);
        }
        println!("Changed against {}:", args.base);
        for (path, why) in &plan.files {
            println!("  {path}  [{why}]");
        }
        let app = plan.app.then_some(plan.affected());
        unlisted = unlisted_test_files(&repo).map_err(|e| format!("cannot read the tests: {e}"))?;
        (rules::checks(&plan, &programs, host), app)
    };
    for (file, main) in &unlisted {
        let name = file.file_stem().unwrap().to_string_lossy();
        println!(
            "  UNLISTED   {} is never compiled: add `mod {name};` to {}",
            file.display(),
            main.display()
        );
    }
    println!("Required on this host ({}):", host.os);
    print(&checks);
    let manual = app.map(|place| {
        format!(
            "run the real app or service {place}, try the change, \
             and attach captures or output to the PR"
        )
    });
    if let Some(manual) = &manual {
        println!("  manual     {manual}");
    }
    println!("{MORE}");
    Ok(if args.print {
        ExitCode::SUCCESS
    } else {
        execute(&repo, &checks, manual.as_deref(), !unlisted.is_empty())
    })
}

fn main() -> ExitCode {
    let result = parse(std::env::args().skip(1)).and_then(|args| match args {
        Some(args) => check_change(args),
        None => {
            print!("{HELP}");
            Ok(ExitCode::SUCCESS)
        }
    });
    result.unwrap_or_else(|e| {
        eprintln!("Error: {e}");
        ExitCode::from(2)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admission_wraps_live_suites_without_changing_cargo_arguments() {
        let gate = Path::new("/tools/browser-gate");
        for args in [
            "nextest run --locked --no-fail-fast",
            "test --locked",
            "test --locked --test site_cookies --test context_fixtures",
        ] {
            let words: Vec<_> = format!("cargo {args}")
                .split_whitespace()
                .map(str::to_owned)
                .collect();
            let gated = check_command(Path::new("."), &words, Some(gate));
            assert_eq!(gated.get_program(), gate);
            assert_eq!(
                gated.get_args().collect::<Vec<_>>(),
                ["run", "--"]
                    .into_iter()
                    .chain(words.iter().map(String::as_str))
                    .collect::<Vec<_>>()
            );
            let plain = check_command(Path::new("."), &words, None);
            assert_eq!(plain.get_program(), "cargo");
            assert!(plain.get_args().eq(args.split_whitespace()));
            let threads = plain.get_envs().find(|(k, _)| *k == "RUST_TEST_THREADS");
            if words[1] == "test" && std::env::var_os("RUST_TEST_THREADS").is_none() {
                assert_eq!(threads.unwrap().1.unwrap(), "2");
            } else {
                assert!(threads.is_none());
            }
        }
        for args in [
            "cargo test --locked --doc",
            "cargo test --locked --no-fail-fast --test page_view",
            "cargo test --manifest-path scripts/check/Cargo.toml --locked",
            "cargo clippy --locked",
            "cargo fmt --all --check",
        ] {
            let words: Vec<_> = args.split_whitespace().map(str::to_owned).collect();
            assert_eq!(
                check_command(Path::new("."), &words, Some(gate)).get_program(),
                "cargo"
            );
        }
    }

    fn root() -> PathBuf {
        repo(Path::new(".")).unwrap()
    }

    /// The `[[test]]` targets of `manifest` with `test = false`.
    fn untested(manifest: &str) -> Vec<String> {
        manifest
            .split("\n[")
            .filter(|section| section.starts_with("[test]]"))
            .filter(|section| section.lines().any(|l| l.trim() == "test = false"))
            .filter_map(|section| {
                let name = section
                    .lines()
                    .find_map(|l| l.strip_prefix("name = \""))?
                    .strip_suffix('"')?;
                Some(name.to_owned())
            })
            .collect()
    }

    /// Plain `cargo test` must never take the desktop lock.
    #[test]
    fn exactly_the_window_programs_are_left_out_of_cargo_test() {
        let programs = programs(&root()).unwrap();
        assert!(!programs.is_empty());
        for krate in std::fs::read_dir(root().join("crates")).unwrap() {
            let krate = krate.unwrap();
            let name = krate.file_name().to_string_lossy().into_owned();
            let manifest = std::fs::read_to_string(krate.path().join("Cargo.toml")).unwrap();
            let mut left_out = untested(&manifest.replace("\r\n", "\n"));
            left_out.sort();
            let window: Vec<_> = programs
                .iter()
                .filter(|p| p.krate == name)
                .map(|p| p.name.clone())
                .collect();
            assert_eq!(left_out, window, "crates/{name}/Cargo.toml: `test = false`");
        }
    }

    #[test]
    fn a_test_file_without_a_mod_line_is_unlisted() {
        let dir = std::env::temp_dir().join(format!("clast-check-mods-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let program = dir.join("crates/one/tests/integration");
        std::fs::create_dir_all(program.join("nested")).unwrap();
        std::fs::create_dir_all(program.join("fixtures")).unwrap();
        std::fs::create_dir_all(dir.join("crates/two/tests")).unwrap();
        let write = |path: PathBuf, text: &str| std::fs::write(path, text).unwrap();
        write(
            program.join("main.rs"),
            "//! Tests.\n\nmod listed;\npub mod public;\n#[cfg(unix)]\nmod gated;\nmod noted; // why\n// mod forgotten;\n",
        );
        for name in ["listed", "public", "gated", "noted", "forgotten"] {
            write(program.join(format!("{name}.rs")), "");
        }
        write(program.join("nested/mod.rs"), "");
        write(program.join("fixtures/page.html"), "");
        write(program.join("notes.txt"), "");
        // A single-file test and a directory without main.rs are not programs.
        write(dir.join("crates/two/tests/alone.rs"), "");
        std::fs::create_dir_all(dir.join("crates/two/tests/support")).unwrap();
        write(dir.join("crates/two/tests/support/lock.rs"), "");

        let main = PathBuf::from("crates/one/tests/integration/main.rs");
        let found = unlisted_test_files(&dir).unwrap();
        assert_eq!(
            found,
            [
                (
                    program
                        .join("forgotten.rs")
                        .strip_prefix(&dir)
                        .unwrap()
                        .to_owned(),
                    main.clone()
                ),
                (
                    program
                        .join("nested")
                        .strip_prefix(&dir)
                        .unwrap()
                        .to_owned(),
                    main
                ),
            ]
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn every_test_file_in_this_repository_is_listed() {
        assert_eq!(unlisted_test_files(&root()).unwrap(), []);
    }

    #[test]
    fn only_the_real_desktop_lock_makes_a_window_program() {
        for (source, takes) in [
            ("let _desktop = window_lock::acquire();", true),
            ("spawn_blocking(window_lock::acquire)", true),
            ("window_lock::acquire_at(&path, LIMIT, sleep)", false),
            ("use window_lock::acquire_at;", false),
            (
                "window_lock::acquire_at(p, l, w); window_lock::acquire()",
                true,
            ),
            ("mod window_lock;", false),
        ] {
            assert_eq!(takes_desktop(source), takes, "{source}");
        }
    }

    /// The lock reaches a test only through a program the rules find, except
    /// the lock's own test, which opens no window.
    #[test]
    fn only_window_programs_include_the_desktop_lock() {
        let own_test = root().join("crates/service/tests/window_lock.rs");
        let mut dirs = vec![root().join("crates"), root().join("bench")];
        let mut including = 0;
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                } else if path != own_test
                    && path.extension().is_some_and(|e| e == "rs")
                    && std::fs::read_to_string(&path)
                        .unwrap()
                        .contains("support/window_lock.rs")
                {
                    including += 1;
                }
            }
        }
        assert_eq!(including, programs(&root()).unwrap().len());
    }

    #[test]
    fn changes_include_both_ends_of_a_rename_deletions_and_untracked_files() {
        let dir = std::env::temp_dir().join(format!("clast-check-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // Plumbing, so the person's hooks and signing settings stay out.
        let plumb = |args: &[&str]| {
            let output = Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(args)
                .env("GIT_AUTHOR_NAME", "check")
                .env("GIT_AUTHOR_EMAIL", "check@example.invalid")
                .env("GIT_COMMITTER_NAME", "check")
                .env("GIT_COMMITTER_EMAIL", "check@example.invalid")
                .output()
                .unwrap();
            assert!(output.status.success(), "git {args:?}");
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        };
        let write = |name: &str, text: &str| std::fs::write(dir.join(name), text).unwrap();
        plumb(&["init", "-q"]);
        write("gone.rs", "#[cfg(target_os = \"macos\")]\nfn f() {}\n");
        write("old.rs", "fn old() {}\n");
        write("edited.rs", "fn a() {}\n");
        write("same.rs", "fn same() {}\n");
        plumb(&["add", "-A"]);
        let tree = plumb(&["write-tree"]);
        let commit = plumb(&["commit-tree", &tree, "-m", "base"]);
        plumb(&["update-ref", "HEAD", &commit]);

        std::fs::remove_file(dir.join("gone.rs")).unwrap();
        plumb(&["mv", "old.rs", "new.rs"]);
        write("edited.rs", "fn b() {}\n");
        write("untracked.rs", "fn u() {}\n");
        // Staged, then restored in the working tree.
        write("same.rs", "#[cfg(target_os = \"linux\")]\nfn f() {}\n");
        plumb(&["add", "same.rs"]);
        write("same.rs", "fn same() {}\n");

        let found = changes(&dir, "HEAD").unwrap();
        let paths: Vec<_> = found.iter().map(|c| (&*c.path, c.mac_gated)).collect();
        let linux: Vec<_> = found.iter().filter(|c| c.linux_gated).collect();
        assert_eq!(
            paths,
            [
                ("edited.rs", false),
                ("gone.rs", true),
                ("new.rs", false),
                ("old.rs", false),
                ("same.rs", false),
                ("untracked.rs", false),
            ]
        );
        assert_eq!(linux.len(), 1, "{linux:?}");
        assert!(changes(&dir, "no-such-ref").is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The checkout the command runs in, not the one it was built from.
    #[test]
    fn the_repository_comes_from_the_invocation_directory() {
        let other = std::env::temp_dir().join(format!("clast-check-repo-{} ", std::process::id()));
        let _ = std::fs::remove_dir_all(&other);
        let inside = other.join("scripts/check");
        std::fs::create_dir_all(&inside).unwrap();
        git(&other, &["init", "-q"]).unwrap();
        assert!(repo(&other).is_err(), "not this repository");
        std::fs::copy("Cargo.toml", inside.join("Cargo.toml")).unwrap();
        let found = repo(&inside).unwrap().canonicalize().unwrap();
        assert_eq!(found, other.canonicalize().unwrap());
        std::fs::remove_dir_all(&other).unwrap();
    }

    #[test]
    fn nextest_versions_without_default_filter_are_not_used() {
        assert!(nextest_supported(
            "cargo-nextest 0.9.152 (26ebeda79 2026-11-13)\n"
        ));
        assert!(nextest_supported("cargo-nextest 0.9.77\n"));
        assert!(nextest_supported("cargo-nextest 1.0.0-rc.1\n"));
        assert!(!nextest_supported("cargo-nextest 0.9.76\n"));
        assert!(!nextest_supported("garbage"));
    }

    #[test]
    fn json_strings_undo_escapes() {
        let line = r#"{"target":{"name":"clast-browserd"},"executable":"/a \"b\"/t\tab/C:\\x\\clast-browserd","fresh":true}"#;
        assert_eq!(
            json_string(line, "executable").as_deref(),
            Some("/a \"b\"/t\tab/C:\\x\\clast-browserd")
        );
        assert_eq!(json_string(line, "missing"), None);
        let control = r#"{"executable":"/f\fd\u001fe/clast-browserd"}"#;
        assert_eq!(
            json_string(control, "executable").as_deref(),
            Some("/f\u{c}d\u{1f}e/clast-browserd")
        );
    }

    #[test]
    fn arguments() {
        let parse = |args: &[&str]| super::parse(args.iter().map(|a| (*a).to_owned()));
        let args = parse(&["window", "page_view", "--print"]).unwrap().unwrap();
        assert_eq!(args.window.unwrap(), ["page_view"]);
        assert!(args.print);
        assert_eq!(parse(&["--base", "x"]).unwrap().unwrap().base, "x");
        assert!(parse(&["--help"]).unwrap().is_none());
        for wrong in [
            &["--base"][..],
            &["--bse", "x"],
            &["window", "--base", "x"],
            &["page_view"],
        ] {
            assert!(parse(wrong).is_err(), "{wrong:?}");
        }
    }
}
