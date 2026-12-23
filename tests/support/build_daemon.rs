use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

/// Cargo places test binaries in deps/ or build/<package>/<hash>/out/.
pub fn profile_dir(exe: &Path) -> Option<&Path> {
    let dir = exe.parent()?;
    if dir.ends_with("deps") {
        return dir.parent();
    }
    let build = dir.ancestors().nth(3)?;
    if dir.ends_with("out") && build.ends_with("build") {
        return build.parent();
    }
    None
}

/// Prefer an explicit daemon or the one built alongside workspace tests.
/// Standalone package tests may need to build the sibling binary first.
///
/// On macOS every `cargo build` removes and recreates the binary, also when
/// nothing changed. The copy is only ever replaced by a rename, so two test
/// binaries that run at once in one checkout never find it missing.
pub fn build_daemon() -> PathBuf {
    static DAEMON: OnceLock<PathBuf> = OnceLock::new();
    DAEMON
        .get_or_init(|| {
            if let Some(path) = std::env::var_os("CLAST_TEST_DAEMON_BIN") {
                return keep(Path::new(&path)).expect("keep CLAST_TEST_DAEMON_BIN");
            }
            let exe = std::env::current_exe().unwrap();
            let daemon = profile_dir(&exe)
                .map(|dir| dir.join(format!("clast-browserd{}", std::env::consts::EXE_SUFFIX)));
            // A build in another process can remove the binary before it is
            // linked; building again brings it back.
            for _ in 0..10 {
                let kept = match daemon.as_deref().filter(|path| path.is_file()) {
                    Some(path) => keep(path),
                    None => keep(&cargo_build()),
                };
                match kept {
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    kept => return kept.unwrap(),
                }
            }
            panic!("other builds kept removing the daemon binary");
        })
        .clone()
}

/// Links `built` to a name Cargo does not write, in the same directory: the
/// daemon looks for the Mac app beside itself.
pub fn keep(built: &Path) -> std::io::Result<PathBuf> {
    // Windows starts `name.exe`, if there is one, for a `name` without it.
    let name = format!("clast-browserd-for-tests{}", std::env::consts::EXE_SUFFIX);
    let kept = built.with_file_name(name);
    let new = built.with_file_name(format!("clast-browserd-for-tests.{}", std::process::id()));
    let _ = std::fs::remove_file(&new);
    std::fs::hard_link(built, &new)?;
    std::fs::rename(&new, &kept)?;
    // Renaming onto a link to the same file does nothing and leaves `new`.
    let _ = std::fs::remove_file(&new);
    Ok(kept)
}

/// Builds the daemon and returns the path Cargo reports.
fn cargo_build() -> PathBuf {
    let output = Command::new(env!("CARGO"))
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
