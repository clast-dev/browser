use std::fs::File;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::Command;
use std::time::Instant;

/// Waits until no other native test of this user, in any checkout, uses the
/// desktop. Windows of two tests cover each other, and they share the
/// clipboard, the frontmost app and WebKit's store directory.
///
/// Hold the result for the whole test: the lock ends with the file, also when
/// the process is killed. `lockf ~/.cache/clast-native-window.lock <command>`
/// takes the same lock, and a test inside such a command runs under it.
#[must_use]
pub fn acquire() -> Option<File> {
    let dir = std::env::home_dir().unwrap().join(".cache");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("clast-native-window.lock");
    if held_by_ancestor(&path) {
        return None;
    }
    let start = Instant::now();
    loop {
        let file = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .unwrap();
        if file.try_lock().is_err() {
            eprintln!("waiting for another native test: {}", path.display());
            file.lock().unwrap();
        }
        // `lockf` without `-k` removes the file when it ends. A lock on the
        // removed file excludes nobody, so take the new one.
        let ours = file.metadata().unwrap().ino();
        if std::fs::metadata(&path).is_ok_and(|now| now.ino() == ours) {
            eprintln!("native window lock after {:.1?}", start.elapsed());
            return Some(file);
        }
    }
}

/// Whether a `lockf` this process runs under holds `path`: waiting for it
/// would never end.
fn held_by_ancestor(path: &Path) -> bool {
    let mut pid = std::os::unix::process::parent_id();
    while pid > 1 {
        let output = Command::new("ps")
            .args(["-o", "ppid=,command=", "-p", &pid.to_string()])
            .output()
            .unwrap();
        let line = String::from_utf8_lossy(&output.stdout);
        let Some((parent, command)) = line.trim().split_once(' ') else {
            return false;
        };
        let program = command.split_whitespace().next().unwrap_or_default();
        if program.ends_with("lockf") && command.contains(&*path.to_string_lossy()) {
            return true;
        }
        pid = parent.parse().unwrap();
    }
    false
}
