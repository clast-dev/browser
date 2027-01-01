//! Where a browser's download waits until it is whole, and how it then gets
//! its place without replacing another file.

use std::fs;
use std::io::{self, ErrorKind, Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::files::{Private, create_private_dir, hard_link_unavailable};
use tempfile::TempDir;
use tokio::sync::watch;

/// Staging directories start with this, then the owning process's id.
const PREFIX: &str = "context-";

pub struct Staging(TempDir);

/// Removes the staging directories in `base` whose process is gone.
fn sweep(base: &Path) {
    for entry in fs::read_dir(base).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let owner = name
            .to_str()
            .and_then(|name| name.strip_prefix(PREFIX)?.split_once('-'))
            .and_then(|(pid, _)| u32::try_from(pid.parse::<i32>().ok()?).ok());
        if owner.is_some_and(|pid| pid > 0 && !crate::process::exists(pid)) {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

impl Staging {
    pub fn new(profile: &Path) -> io::Result<Self> {
        let base = profile.join("download-staging");
        create_private_dir(&base)?;
        // A kept profile still has what a process left that was killed.
        sweep(&base);
        let mut builder = tempfile::Builder::new();
        let prefix = format!("{PREFIX}{}-", std::process::id());
        builder.prefix(&prefix);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(fs::Permissions::from_mode(0o700));
        }
        builder.tempdir_in(base).map(Self)
    }

    pub fn path(&self) -> &Path {
        self.0.path()
    }

    /// Removes what is at the final name. The part is Chromium's to remove
    /// when it cancels: on Unix it first puts an empty file at the final name
    /// and then moves the part there, so without the part that file stays.
    pub fn discard(&self, guid: &str) {
        let _ = fs::remove_file(self.path().join(guid));
    }

    /// Chromium can still put a file at the final name after this.
    pub fn discard_part(&self, guid: &str) {
        let _ = fs::remove_file(self.path().join(format!("{guid}.crdownload")));
    }

    /// The downloads that have a file here.
    pub fn guids(&self) -> Vec<String> {
        let files = fs::read_dir(self.path()).into_iter().flatten().flatten();
        files
            .filter_map(|file| file.file_name().into_string().ok())
            .map(|name| name.trim_end_matches(".crdownload").to_owned())
            .collect()
    }

    pub fn in_progress(&self, guid: &str) -> bool {
        self.path().join(format!("{guid}.crdownload")).is_file()
    }

    /// How much of an unfinished download is here.
    pub fn part_size(&self, guid: &str) -> Option<u64> {
        let part = self.path().join(format!("{guid}.crdownload"));
        Some(part.metadata().ok()?.len())
    }
}

/// The saves of one browser process. The service ends without waiting for
/// blocking work, so a stop first lets each copy remove its partial file.
#[derive(Default)]
pub struct Saves(watch::Sender<(bool, usize)>);

impl Saves {
    fn begin(&self) -> Option<Saving<'_>> {
        self.0
            .send_if_modified(|(stopped, running)| {
                *running += usize::from(!*stopped);
                !*stopped
            })
            .then(|| Saving(self))
    }

    fn stopped(&self) -> bool {
        self.0.borrow().0
    }

    /// Refuses new saves and waits for the running ones to clean up.
    pub async fn stop(&self) {
        self.0.send_modify(|(stopped, _)| *stopped = true);
        let mut state = self.0.subscribe();
        let ended = state.wait_for(|(_, running)| *running == 0);
        let _ = tokio::time::timeout(Duration::from_secs(5), ended).await;
    }
}

struct Saving<'a>(&'a Saves);

impl Drop for Saving<'_> {
    fn drop(&mut self) {
        self.0.0.send_modify(|(_, running)| *running -= 1);
    }
}

fn ended() -> io::Error {
    io::Error::new(ErrorKind::Interrupted, "download context ended")
}

/// Publish a complete file. Another volume gets it under a temporary name
/// first, so the target never holds a part of it.
pub fn save(
    staging: &Staging,
    guid: &str,
    target: &Path,
    replace: bool,
    open: &AtomicBool,
    saves: &Saves,
) -> io::Result<()> {
    let _saving = saves.begin().ok_or_else(ended)?;
    save_using(staging, guid, target, replace, open, saves, |from, to| {
        fs::hard_link(from, to)
    })
}

fn save_using(
    staging: &Staging,
    guid: &str,
    target: &Path,
    replace: bool,
    open: &AtomicBool,
    saves: &Saves,
    link: impl Fn(&Path, &Path) -> io::Result<()>,
) -> io::Result<()> {
    let source = staging.path().join(guid);
    let mut file = fs::OpenOptions::new().read(true).open_no_follow(&source)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::other("download is not a regular file"));
    }
    #[cfg(target_os = "macos")]
    crate::files::quarantine_download(&file)?;

    let going = || {
        if open.load(Ordering::Acquire) && !saves.stopped() {
            Ok(())
        } else {
            Err(ended())
        }
    };
    let publish = |source: &Path| {
        going()?;
        match fs::symlink_metadata(target) {
            Ok(meta) if meta.is_file() && replace => {}
            Ok(_) => {
                return Err(io::Error::new(
                    ErrorKind::AlreadyExists,
                    "save target is occupied",
                ));
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        // A drive that stalled may answer after the workspace ended.
        going()?;
        if replace {
            fs::rename(source, target)
        } else {
            link(source, target)
        }
    };

    let mut result = publish(&source);
    let mut copied = None;
    if result
        .as_ref()
        .is_err_and(|e| e.kind() == ErrorKind::CrossesDevices)
    {
        let parent = target
            .parent()
            .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "save path has no parent"))?;
        let mut copying = tempfile::NamedTempFile::new_in(parent)?;
        copy_download(
            &mut file,
            copying.as_file_mut(),
            metadata.permissions(),
            going,
        )?;
        result = publish(copying.path());
        copied = Some(copying);
    }

    if !replace && result.as_ref().is_err_and(hard_link_unavailable) {
        going()?;
        // Creating the name fails if it is taken. The complete file then
        // takes the place of the empty one. Such a volume has no single step
        // for both, so a file put there in between is lost.
        drop(
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(target)?,
        );
        let complete = copied.as_ref().map_or(source.as_path(), |file| file.path());
        result = going().and_then(|()| fs::rename(complete, target));
        if result.is_err() && fs::symlink_metadata(target).is_ok_and(|file| file.len() == 0) {
            fs::remove_file(target)?;
        }
    }
    result
}

fn copy_download(
    source: &mut fs::File,
    output: &mut fs::File,
    permissions: fs::Permissions,
    going: impl Fn() -> io::Result<()>,
) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    if let Err(error) = crate::files::quarantine_download(output)
        && error.kind() != ErrorKind::Unsupported
    {
        return Err(error);
    }
    let mut buffer = vec![0; 1 << 20];
    loop {
        going()?;
        match source.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => output.write_all(&buffer[..read])?,
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    output.set_permissions(permissions)?;
    output.sync_all()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn the_disk_tells_its_free_space() {
        let dir = tempfile::tempdir().unwrap();
        assert!(crate::files::free_space(dir.path()).unwrap() > 0);
        assert!(crate::files::free_space(&dir.path().join("none")).is_err());
    }

    #[test]
    fn staging_removes_what_an_ended_process_left_and_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let mut ended = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--list")
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        ended.wait().unwrap();
        let running = Staging::new(dir.path()).unwrap();
        let base = dir.path().join("download-staging");
        let left = base.join(format!("{PREFIX}{}-abc", ended.id()));
        fs::create_dir(&left).unwrap();
        fs::write(left.join("part"), "part").unwrap();

        let another = Staging::new(dir.path()).unwrap();
        assert!(!left.exists());
        assert!(running.path().exists() && another.path().exists());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_saved_download_keeps_its_quarantine_attribute() {
        let dir = tempfile::tempdir().unwrap();
        let staging = Staging::new(dir.path()).unwrap();
        fs::write(staging.path().join("guid"), b"download").unwrap();
        let target = dir.path().join("target");
        save(
            &staging,
            "guid",
            &target,
            false,
            &AtomicBool::new(true),
            &Saves::default(),
        )
        .unwrap();
        assert_quarantined(&target);
    }

    #[cfg(target_os = "macos")]
    fn assert_quarantined(target: &Path) {
        let read = std::process::Command::new("/usr/bin/xattr")
            .args(["-p", "com.apple.quarantine"])
            .arg(target)
            .output()
            .unwrap();
        assert!(
            read.status.success(),
            "{}",
            String::from_utf8_lossy(&read.stderr)
        );
        assert!(String::from_utf8_lossy(&read.stdout).contains(";Clast Browser;"));
    }

    #[test]
    fn cross_volume_copy_keeps_the_staged_mode() {
        let dir = tempfile::tempdir().unwrap();
        let staging = Staging::new(dir.path()).unwrap();
        let source = staging.path().join("guid");
        fs::write(&source, b"download").unwrap();
        fs::set_permissions(&source, fs::Permissions::from_mode(0o644)).unwrap();
        let target = dir.path().join("target");
        save_using(
            &staging,
            "guid",
            &target,
            false,
            &AtomicBool::new(true),
            &Saves::default(),
            |from, to| {
                if from == source {
                    return Err(ErrorKind::CrossesDevices.into());
                }
                fs::hard_link(from, to)
            },
        )
        .unwrap();
        assert_eq!(
            target.metadata().unwrap().permissions().mode() & 0o777,
            0o644
        );
        #[cfg(target_os = "macos")]
        assert_quarantined(&target);
    }

    #[test]
    fn without_hard_links_a_save_creates_a_new_name_and_preserves_a_racing_file() {
        let dir = tempfile::tempdir().unwrap();
        let staging = Staging::new(dir.path()).unwrap();
        let source = staging.path().join("guid");
        fs::write(&source, b"download").unwrap();
        let target = dir.path().join("target");
        let save = |race| {
            save_using(
                &staging,
                "guid",
                &target,
                false,
                &AtomicBool::new(true),
                &Saves::default(),
                |from, to| {
                    if from == source {
                        return Err(ErrorKind::CrossesDevices.into());
                    }
                    if race {
                        fs::write(to, b"racing file")?;
                    }
                    Err(ErrorKind::Unsupported.into())
                },
            )
        };
        save(false).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"download");
        #[cfg(target_os = "macos")]
        assert_quarantined(&target);
        fs::remove_file(&target).unwrap();
        let error = save(true).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&target).unwrap(), b"racing file");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stopping_the_browser_ends_a_running_copy_and_removes_its_file() {
        let dir = tempfile::tempdir().unwrap();
        let staging = Staging::new(dir.path()).unwrap();
        let source = staging.path().join("guid");
        fs::File::create(&source).unwrap().set_len(1 << 30).unwrap();
        let folder = dir.path().join("folder");
        fs::create_dir(&folder).unwrap();
        let (saves, open) = (Saves::default(), AtomicBool::new(true));
        let copied = || {
            let files = fs::read_dir(&folder).unwrap().flatten();
            files
                .filter_map(|file| file.metadata().ok())
                .map(|file| file.len())
                .sum::<u64>()
        };
        std::thread::scope(|scope| {
            let saving = scope.spawn(|| {
                let _saving = saves.begin().unwrap();
                let target = folder.join("target");
                save_using(
                    &staging,
                    "guid",
                    &target,
                    false,
                    &open,
                    &saves,
                    |from, to| {
                        if from == source {
                            return Err(ErrorKind::CrossesDevices.into());
                        }
                        fs::hard_link(from, to)
                    },
                )
            });
            while copied() == 0 && !saving.is_finished() {
                std::thread::yield_now();
            }
            tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current().block_on(saves.stop());
            });
            assert_eq!(saves.0.borrow().1, 0, "a save still ran after the stop");
            assert_eq!(fs::read_dir(&folder).unwrap().count(), 0);
            let error = saving.join().unwrap().unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Interrupted);
        });
        assert!(saves.begin().is_none(), "a save began after the stop");
    }

    #[test]
    fn a_download_never_follows_a_symlink_in_the_save_location() {
        let dir = tempfile::tempdir().unwrap();
        let staging = Staging::new(dir.path()).unwrap();
        fs::write(staging.path().join("guid"), b"new").unwrap();
        let original = dir.path().join("original");
        fs::write(&original, b"original").unwrap();
        let target = dir.path().join("target");
        std::os::unix::fs::symlink(&original, &target).unwrap();
        for replace in [false, true] {
            assert_eq!(
                save(
                    &staging,
                    "guid",
                    &target,
                    replace,
                    &AtomicBool::new(true),
                    &Saves::default()
                )
                .unwrap_err()
                .kind(),
                ErrorKind::AlreadyExists
            );
            assert_eq!(fs::read(&original).unwrap(), b"original");
            assert!(fs::symlink_metadata(&target).unwrap().is_symlink());
        }
    }
}
