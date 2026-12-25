use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

/// Returns a copy of `clast-browserd` that later builds leave alone.
///
/// Uses `CLAST_TEST_DAEMON_BIN` when a caller (such as CI after
/// `cargo test --locked --no-run`) vouches for a freshly built binary;
/// otherwise builds `clast-browserd` via Cargo so standalone package,
/// single-test and window runs never exercise a stale daemon.
///
/// On macOS every `cargo build` removes and recreates the binary, also when
/// nothing changed. The copy is only ever replaced by a rename, so two test
/// binaries that run at once in one checkout never find it missing.
pub fn build_daemon() -> PathBuf {
    static DAEMON: OnceLock<PathBuf> = OnceLock::new();
    DAEMON
        .get_or_init(|| {
            if let Some(path) = std::env::var_os("CLAST_TEST_DAEMON_BIN") {
                return keep_locked(Path::new(&path)).expect("keep CLAST_TEST_DAEMON_BIN");
            }
            // A build in another process can remove the binary before it is
            // linked; building again brings it back.
            for _ in 0..10 {
                match keep_locked(&cargo_build()) {
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    kept => return kept.unwrap(),
                }
            }
            panic!("other builds kept removing the daemon binary");
        })
        .clone()
}

/// [`keep`] with one test process at a time. Nextest starts a process per
/// test: without the lock several relinked the copy while others started it,
/// and macOS (`syspolicyd`) killed a daemon whose path went missing during
/// its launch check. With it, the first process links this build and the
/// rest find it in place.
fn keep_locked(built: &Path) -> std::io::Result<PathBuf> {
    let lock = std::fs::File::create(built.with_file_name("clast-browserd-for-tests.lock"))?;
    lock.lock()?;
    keep(built)
}

/// Links `built` to a name Cargo does not write, in the same directory: the
/// daemon looks for the Mac app beside itself.
pub fn keep(built: &Path) -> std::io::Result<PathBuf> {
    // Windows starts `name.exe`, if there is one, for a `name` without it.
    let name = format!("clast-browserd-for-tests{}", std::env::consts::EXE_SUFFIX);
    let kept = built.with_file_name(name);
    // Nextest calls this in every test process. Leave a copy that is already
    // this build alone instead of relinking it while other tests start it.
    if same_file(built, &kept) {
        return Ok(kept);
    }
    let new = built.with_file_name(format!("clast-browserd-for-tests.{}", std::process::id()));
    let _ = std::fs::remove_file(&new);
    std::fs::hard_link(built, &new)?;
    std::fs::rename(&new, &kept)?;
    // Renaming onto a link to the same file does nothing and leaves `new`.
    let _ = std::fs::remove_file(&new);
    Ok(kept)
}

#[cfg(unix)]
fn same_file(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (std::fs::metadata(a), std::fs::metadata(b)) {
        (Ok(a), Ok(b)) => (a.dev(), a.ino()) == (b.dev(), b.ino()),
        _ => false,
    }
}

/// Links of one file share its size and write time; another build differs.
/// Windows cannot replace a program that is running.
#[cfg(not(unix))]
fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::metadata(a), std::fs::metadata(b)) {
        (Ok(a), Ok(b)) => {
            a.len() == b.len()
                && a.modified()
                    .ok()
                    .is_some_and(|m| b.modified().ok() == Some(m))
        }
        _ => false,
    }
}

/// Builds the daemon and returns the path Cargo reports.
fn cargo_build() -> PathBuf {
    let mut cargo = Command::new(env!("CARGO"));
    // Cargo describes the test's package in its environment. Build scripts
    // that read those variables (`ring` reads `CARGO_PKG_NAME`) would see a
    // change, rebuild here, and rebuild again in the next plain `cargo` run.
    for (name, _) in std::env::vars_os() {
        let name = name.to_string_lossy().into_owned();
        if name.starts_with("CARGO_PKG_") || name.starts_with("CARGO_MANIFEST_") {
            cargo.env_remove(name);
        }
    }
    let output = cargo
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .args([
            "build",
            "--locked",
            "-p",
            "clast-browser-service",
            "--bin",
            "clast-browserd",
            "--message-format=json-render-diagnostics",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "daemon build failed: {}\n{}",
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&output.stdout),
    );
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .find_map(|message| {
            (message["target"]["name"] == "clast-browserd")
                .then(|| message["executable"].as_str().map(PathBuf::from))
                .flatten()
        })
        .expect("Cargo reports the daemon executable")
}
