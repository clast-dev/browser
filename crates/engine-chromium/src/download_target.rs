use std::fs;
use std::io::{self, ErrorKind, Read, Seek, Write};
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use clast_browser_os::files::{Private, create_private_dir, hard_link_unavailable};
use tempfile::TempDir;
use tokio::sync::watch;

pub(super) struct Staging(TempDir);

impl Staging {
    pub(super) fn new(profile: &Path) -> io::Result<Self> {
        // The daemon owns this profile and removes it after an unclean exit.
        let base = profile.join("download-staging");
        create_private_dir(&base)?;
        let mut builder = tempfile::Builder::new();
        builder.prefix("context-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(fs::Permissions::from_mode(0o700));
        }
        builder.tempdir_in(base).map(Self)
    }

    pub(super) fn path(&self) -> &Path {
        self.0.path()
    }

    pub(super) fn discard(&self, guid: &str) {
        let _ = fs::remove_file(self.path().join(guid));
        let _ = fs::remove_file(self.path().join(format!("{guid}.crdownload")));
    }

    pub(super) fn in_progress(&self, guid: &str) -> bool {
        self.path().join(format!("{guid}.crdownload")).is_file()
    }
}

/// The saves of one browser process. The service ends without waiting for
/// blocking work, so a stop first lets each copy remove its partial file.
#[derive(Default)]
pub(super) struct Saves(watch::Sender<(bool, usize)>);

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
    pub(super) async fn stop(&self) {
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

/// Publish a complete file. On a filesystem without links, an exclusive
/// create protects a new name while its bytes are copied.
pub(super) fn save(
    staging: &Staging,
    guid: &str,
    target: &Path,
    replace: bool,
    open: &Mutex<bool>,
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
    open: &Mutex<bool>,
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
    clast_browser_os::files::quarantine_download(&file)?;

    let check_open = |open: bool| {
        if open && !saves.stopped() {
            Ok(())
        } else {
            Err(ended())
        }
    };
    let going = || check_open(*open.lock().unwrap_or_else(|e| e.into_inner()));
    let publish = |source: &Path| {
        let open = open.lock().unwrap_or_else(|e| e.into_inner());
        check_open(*open)?;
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
        if replace {
            fs::rename(source, target)
        } else {
            link(source, target)
        }
    };

    let mut result = publish(&source);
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
    }

    if !replace && result.as_ref().is_err_and(hard_link_unavailable) {
        file.rewind()?;
        let mut created = {
            let open = open.lock().unwrap_or_else(|e| e.into_inner());
            check_open(*open)?;
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .private()
                .open(target)?
        };
        result = copy_download(&mut file, &mut created, metadata.permissions(), going)
            .and_then(|()| going());
        drop(created);
        if result.is_err() {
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
    if let Err(error) = clast_browser_os::files::quarantine_download(output)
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
            &Mutex::new(true),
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
            &Mutex::new(true),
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
                &Mutex::new(true),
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
        fs::write(&source, vec![7; 3 << 20]).unwrap();
        let folder = dir.path().join("folder");
        fs::create_dir(&folder).unwrap();
        for links in [true, false] {
            let saves = Saves::default();
            let (reached, copying) = std::sync::mpsc::channel();
            std::thread::scope(|scope| {
                let saving = scope.spawn(|| {
                    let _saving = saves.begin().unwrap();
                    save_using(
                        &staging,
                        "guid",
                        &folder.join("target"),
                        false,
                        &Mutex::new(true),
                        &saves,
                        |from, _| {
                            if links || from != source {
                                reached.send(()).unwrap();
                                // The copy starts only once the browser stops.
                                while !saves.stopped() {
                                    std::thread::yield_now();
                                }
                            }
                            Err(if links || from == source {
                                ErrorKind::CrossesDevices.into()
                            } else {
                                ErrorKind::Unsupported.into()
                            })
                        },
                    )
                });
                copying.recv().unwrap();
                tokio::task::block_in_place(|| {
                    tokio::runtime::Handle::current().block_on(saves.stop());
                });
                assert_eq!(saves.0.borrow().1, 0, "a save still ran after the stop");
                assert_eq!(fs::read_dir(&folder).unwrap().count(), 0);
                assert!(saving.join().unwrap().is_err());
            });
            assert!(saves.begin().is_none(), "a save began after the stop");
        }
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
                    &Mutex::new(true),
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
