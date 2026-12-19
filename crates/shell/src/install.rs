//! Installs a downloaded update (`crate::update`) over the running app:
//! unpacks the zip with `ditto` (plain `unzip` drops the extended attributes
//! a signature needs, `docs/releases.md`), checks the app's signature and
//! build, and after the app quits, a detached helper swaps the bundle and
//! opens it again.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::update::Build;

pub const APP: &str = "Clast Browser.app";
/// The launch agent that keeps the menu bar item (`AtLogin::MenuBar`).
const LOGIN_AGENT: &str = "dev.clast.browser.login";

/// The bundle the running executable sits in, `<bundle>/Contents/MacOS/<exe>`;
/// `None` for a build run from `target/`.
pub fn running_bundle() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?.canonicalize().ok()?;
    let macos = exe.parent()?;
    let bundle = macos.parent()?.parent()?;
    (macos.ends_with("Contents/MacOS") && bundle.extension().is_some_and(|ext| ext == "app"))
        .then(|| bundle.to_owned())
}

/// Where downloads wait for a restart: the user's caches.
pub fn cache_dir() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").filter(|home| !home.is_empty())?;
    Some(PathBuf::from(home).join("Library/Caches/dev.clast.browser/updates"))
}

/// This process's folder for the download of `label` in `cache`. Each
/// shell keeps its own, so one shell's update never touches the app
/// another shell waits to restart into.
pub fn download_dir(cache: &Path, label: &str) -> PathBuf {
    cache.join(format!("{label}-{}", std::process::id()))
}

/// Removes the download folders of processes that ended, and this
/// process's own earlier ones; those of other running shells stay.
pub fn remove_stale_downloads(cache: &Path) {
    let Ok(entries) = std::fs::read_dir(cache) else {
        return;
    };
    let own = std::process::id();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name
            .to_str()
            .and_then(|name| name.rsplit_once('-'))
            .and_then(|(_, pid)| pid.parse::<u32>().ok())
        else {
            continue;
        };
        // A shell that quit to restart handed its folder to the swap helper.
        let helper = std::fs::read_to_string(entry.path().join(HELPER_PID))
            .ok()
            .and_then(|pid| pid.trim().parse::<u32>().ok());
        if (pid == own || !running(pid)) && !helper.is_some_and(running) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// In a download folder, the pid of the swap helper that copies from it.
const HELPER_PID: &str = "helper.pid";

/// Marks the download folder of `app` (`<folder>/<zip name>/Clast
/// Browser.app`) as the swap helper's, so no cleanup removes it while the
/// helper runs.
fn hand_to_helper(app: &Path, helper: u32) -> Result<(), String> {
    let dir = app.ancestors().nth(2).ok_or("The update has no folder")?;
    std::fs::write(dir.join(HELPER_PID), helper.to_string())
        .map_err(|error| format!("{}: {error}", dir.display()))
}

fn running(pid: u32) -> bool {
    Command::new("/bin/kill")
        .arg("-0")
        .arg(pid.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn run(command: &mut Command, what: &str) -> Result<String, String> {
    let output = command
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("{what}: {error}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("{what} failed: {}", stderr.trim()));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// Unpacks `zip` beside it and checks the app inside: a valid signature
/// over the whole bundle, and a `clast-browser --version` that names
/// `expected`. Returns the app's path.
pub fn unpack(zip: &Path, expected: &Build) -> Result<PathBuf, String> {
    let dir = zip.with_extension("");
    if dir.exists() {
        std::fs::remove_dir_all(&dir).map_err(|error| format!("{}: {error}", dir.display()))?;
    }
    run(
        Command::new("/usr/bin/ditto")
            .arg("-x")
            .arg("-k")
            .arg(zip)
            .arg(&dir),
        "Unpacking the update",
    )?;
    let app = dir.join(APP);
    if !app.is_dir() {
        return Err(format!("The update has no {APP}"));
    }
    run(
        Command::new("/usr/bin/codesign")
            .args(["--verify", "--deep", "--strict"])
            .arg(&app),
        "Checking the update's signature",
    )?;
    let printed = run(
        Command::new(app.join("Contents/MacOS/clast-browser")).arg("--version"),
        "Reading the update's version",
    )?;
    if !Build::installed(&printed).is_some_and(|build| build == *expected) {
        return Err(format!("The update is {printed}, not {}", expected.label));
    }
    Ok(app)
}

/// Waits for `$1` to exit, copies `$2` beside `$3`, swaps it in (putting
/// the old app back if that fails) and, when `$4` is 1, restarts the menu
/// bar agent and opens the app. Its staging and rollback copies are its own,
/// named after the app and this helper, and helpers replacing the same app
/// take turns under a lock beside it, taken over when its holder died.
const SWAP: &str = r#"
pid=$1 new=$2 dest=$3 relaunch=$4 agent=$5
while kill -0 "$pid" 2>/dev/null; do sleep 0.2; done
dir=$(dirname "$dest")
name=$(basename "$dest")
lock="$dir/.$name.swap-lock"
until mkdir "$lock" 2>/dev/null; do
  holder=$(cat "$lock/pid" 2>/dev/null)
  if [ -n "$holder" ] && ! kill -0 "$holder" 2>/dev/null; then
    rm -rf "$lock"
    continue
  fi
  sleep 0.2
done
echo $$ >"$lock/pid"
trap 'rm -rf "$lock"' EXIT
staging="$dir/.$name.updating.$$"
old="$dir/.$name.old.$$"
rm -rf "$staging" "$old"
ditto "$new" "$staging" || { rm -rf "$staging"; exit 1; }
mv "$dest" "$old" || { rm -rf "$staging"; exit 1; }
if ! mv "$staging" "$dest"; then
  mv "$old" "$dest"
  exit 1
fi
rm -rf "$old"
echo "updated $dest"
[ "$relaunch" = 1 ] || exit 0
launchctl kickstart -k "gui/$(id -u)/$agent" 2>/dev/null
open "$dest"
"#;

/// Whether the person may replace `bundle`: its folder takes new entries.
pub fn can_replace(bundle: &Path) -> Result<(), String> {
    let dir = bundle.parent().ok_or("The app has no folder")?;
    let probe = dir.join(".clast-browser-update-probe");
    std::fs::write(&probe, b"")
        .and_then(|()| std::fs::remove_file(&probe))
        .map_err(|error| format!("Cannot replace the app in {}: {error}", dir.display()))
}

/// Starts the helper that replaces `bundle` with `app` once process `pid`
/// exits; it outlives this process and logs to `log`. With `relaunch`, it
/// opens the replaced app. The download folder becomes the helper's
/// ([`remove_stale_downloads`] keeps it while the helper runs); when that
/// cannot be recorded, the helper is stopped again.
pub fn swap_after_exit(
    pid: u32,
    app: &Path,
    bundle: &Path,
    relaunch: bool,
    log: &Path,
) -> Result<(), String> {
    use std::os::unix::process::CommandExt as _;

    let log = std::fs::File::create(log).map_err(|error| format!("{}: {error}", log.display()))?;
    let mut helper = Command::new("/bin/sh")
        .arg("-c")
        .arg(SWAP)
        .arg("clast-browser-update")
        .arg(pid.to_string())
        .arg(app)
        .arg(bundle)
        .arg(if relaunch { "1" } else { "0" })
        .arg(LOGIN_AGENT)
        .stdin(Stdio::null())
        .stdout(log.try_clone().map_err(|error| error.to_string())?)
        .stderr(log)
        // Its own process group: quitting the app does not end it.
        .process_group(0)
        .spawn()
        .map_err(|error| format!("Starting the update: {error}"))?;
    hand_to_helper(app, helper.id()).inspect_err(|_| {
        let _ = helper.kill();
        let _ = helper.wait();
    })
}

/// Builds `<dir>/Clast Browser.app` whose `clast-browser --version` prints
/// `build`, ad-hoc signed, and zips it as a release does. For tests.
#[doc(hidden)]
pub fn fixture_zip(dir: &Path, build: &str, name: &str) -> PathBuf {
    let app = dir.join(APP);
    let macos = app.join("Contents/MacOS");
    std::fs::create_dir_all(&macos).unwrap();
    std::fs::write(
        app.join("Contents/Info.plist"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>dev.clast.browser.fixture</string>
<key>CFBundleExecutable</key><string>clast-browser</string>
</dict></plist>
"#,
    )
    .unwrap();
    let exe = macos.join("clast-browser");
    std::fs::write(&exe, format!("#!/bin/sh\necho '{build}'\n")).unwrap();
    run(Command::new("/bin/chmod").arg("755").arg(&exe), "chmod").unwrap();
    run(
        Command::new("/usr/bin/codesign")
            .args(["--force", "--deep", "--sign", "-"])
            .arg(&app),
        "codesign",
    )
    .unwrap();
    let zip = dir.join(name);
    run(
        Command::new("/usr/bin/ditto")
            .args(["-c", "-k", "--keepParent"])
            .arg(&app)
            .arg(&zip),
        "ditto",
    )
    .unwrap();
    zip
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build(id: &str) -> Build {
        Build::installed(id).unwrap()
    }

    #[test]
    fn an_unpacked_update_must_be_signed_and_the_expected_build() {
        let dir = tempfile::tempdir().unwrap();
        let zip = fixture_zip(dir.path(), "0.1.0-alpha.2+abc1234", "update.zip");
        let app = unpack(&zip, &build("0.1.0-alpha.2+abc1234")).unwrap();
        assert!(app.ends_with("update/Clast Browser.app"));
        // Unpacking again replaces the first copy.
        unpack(&zip, &build("0.1.0-alpha.2+abc1234")).unwrap();

        let error = unpack(&zip, &build("0.1.0-alpha.3+abc1234")).unwrap_err();
        assert_eq!(
            error,
            "The update is 0.1.0-alpha.2+abc1234, not 0.1.0-alpha.3"
        );

        // A file changed after signing breaks the signature.
        let other = tempfile::tempdir().unwrap();
        let app = other.path().join(APP);
        fixture_zip(other.path(), "0.1.0-alpha.2+abc1234", "unused.zip");
        std::fs::write(
            app.join("Contents/MacOS/clast-browser"),
            "#!/bin/sh\necho evil\n",
        )
        .unwrap();
        let tampered = other.path().join("tampered.zip");
        run(
            Command::new("/usr/bin/ditto")
                .args(["-c", "-k", "--keepParent"])
                .arg(&app)
                .arg(&tampered),
            "ditto",
        )
        .unwrap();
        let error = unpack(&tampered, &build("0.1.0-alpha.2+abc1234")).unwrap_err();
        assert!(
            error.starts_with("Checking the update's signature failed"),
            "{error}"
        );
    }

    #[test]
    fn stale_downloads_go_and_other_shells_keep_theirs() {
        let cache = tempfile::tempdir().unwrap();
        let mut ended = Command::new("/usr/bin/true").spawn().unwrap();
        let ended_pid = ended.id();
        ended.wait().unwrap();
        let mut other = Command::new("/bin/sleep").arg("5").spawn().unwrap();
        let ours = download_dir(cache.path(), "0.1.0-alpha.2");
        assert!(ours.ends_with(format!("0.1.0-alpha.2-{}", std::process::id())));
        let theirs = cache.path().join(format!("0.1.0-alpha.2-{}", other.id()));
        let gone = cache.path().join(format!("0.1.0-alpha.1-{ended_pid}"));
        // A shell that quit to restart: its helper still copies from it.
        let swapping = cache.path().join(format!("0.1.0-alpha.3-{ended_pid}"));
        for dir in [&ours, &theirs, &gone, &swapping] {
            std::fs::create_dir_all(dir.join(APP)).unwrap();
        }
        std::fs::write(swapping.join(HELPER_PID), other.id().to_string()).unwrap();
        std::fs::write(gone.join(HELPER_PID), ended_pid.to_string()).unwrap();
        std::fs::write(cache.path().join("unrelated"), "").unwrap();

        remove_stale_downloads(cache.path());
        assert!(!ours.exists(), "this shell's earlier download");
        assert!(!gone.exists(), "an ended shell's download, its helper done");
        assert!(theirs.join(APP).is_dir(), "a running shell keeps its own");
        assert!(
            swapping.join(APP).is_dir(),
            "a running helper keeps its own"
        );
        assert!(cache.path().join("unrelated").exists());
        other.kill().unwrap();
        other.wait().unwrap();
    }

    /// An app at `<dir>/<name>` holding a file `mark`.
    fn app(dir: &Path, name: &str, mark: &str) -> PathBuf {
        let app = dir.join(name);
        std::fs::create_dir_all(&app).unwrap();
        std::fs::write(app.join(mark), "").unwrap();
        app
    }

    /// Waits for a helper to log its swap and release the lock on `dest`.
    /// (Its pid stays a zombie of this test process, which never reaps it;
    /// an app's helper outlives the app instead.)
    fn wait_for_helper(dest: &Path, log: &Path) {
        let lock = dest.with_file_name(format!(
            ".{}.swap-lock",
            dest.file_name().unwrap().to_string_lossy()
        ));
        for _ in 0..200 {
            let logged = std::fs::read_to_string(log).is_ok_and(|log| log.contains("updated"));
            if logged && !lock.exists() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        panic!(
            "the helper did not finish: {}",
            std::fs::read_to_string(log).unwrap_or_default()
        );
    }

    fn entries(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn the_helper_swaps_the_bundle_after_the_app_exits() {
        let dir = tempfile::tempdir().unwrap();
        let installed = dir.path().join("Applications");
        let bundle = app(&installed, APP, "old");
        let new = app(&dir.path().join("download/update"), APP, "new");
        can_replace(&bundle).unwrap();

        let mut running_app = Command::new("/bin/sleep").arg("1").spawn().unwrap();
        let log = dir.path().join("swap.log");
        swap_after_exit(running_app.id(), &new, &bundle, false, &log).unwrap();
        let folder = dir.path().join("download");
        let helper = std::fs::read_to_string(folder.join(HELPER_PID)).unwrap();
        assert!(
            running(helper.parse().unwrap()),
            "the download folder names its running helper"
        );
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(bundle.join("old").exists(), "it waits for the app to exit");
        running_app.wait().unwrap();
        wait_for_helper(&bundle, &log);
        let log = std::fs::read_to_string(&log).unwrap();
        assert!(bundle.join("new").exists(), "{log}");
        assert!(!bundle.join("old").exists());
        assert_eq!(
            entries(&installed),
            [APP],
            "no staging copy or lock is left"
        );
    }

    /// Two helpers replacing one app take turns, each installing its own
    /// copy whole; a helper replacing an app of another name beside it
    /// never touches theirs.
    #[test]
    fn helpers_never_mix_their_copies() {
        let dir = tempfile::tempdir().unwrap();
        let installed = dir.path().join("Applications");
        let nightly = "Clast Browser Nightly.app";
        let bundle = app(&installed, APP, "old");
        let other = app(&installed, nightly, "old");
        let mut running_app = Command::new("/bin/sleep").arg("1").spawn().unwrap();
        let mut helpers = Vec::new();
        for (name, target, mark) in [
            ("a", &bundle, "from-a"),
            ("b", &bundle, "from-b"),
            ("c", &other, "from-c"),
        ] {
            let folder = dir.path().join(name);
            let new = app(&folder.join("update"), APP, mark);
            // Big enough that the copies overlap in time.
            std::fs::write(new.join("payload"), vec![0u8; 8 << 20]).unwrap();
            let log = folder.join("swap.log");
            swap_after_exit(running_app.id(), &new, target, false, &log).unwrap();
            helpers.push((target.clone(), log));
        }
        running_app.wait().unwrap();
        for (target, log) in &helpers {
            wait_for_helper(target, log);
        }
        let marks = entries(&bundle);
        assert!(
            marks == ["from-a", "payload"] || marks == ["from-b", "payload"],
            "one helper's copy, whole: {marks:?}"
        );
        assert_eq!(entries(&other), ["from-c", "payload"]);
        assert_eq!(
            entries(&installed),
            [nightly, APP],
            "no staging copy or lock is left"
        );
    }
}
