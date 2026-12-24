use std::fs;
use std::io::{self, ErrorKind};
use std::path::Path;
use std::sync::Mutex;

use clast_browser_os::files::{Private, create_private_dir};
use tempfile::TempDir;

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

/// Publish a complete file atomically. A hard link creates a name only if
/// it is free, even if somebody makes it after the check. Rename replaces
/// the name itself and never follows a link there.
pub(super) fn save(
    staging: &Staging,
    guid: &str,
    target: &Path,
    replace: bool,
    open: &Mutex<bool>,
) -> io::Result<()> {
    let source = staging.path().join(guid);
    let mut file = fs::OpenOptions::new().read(true).open_no_follow(&source)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("download is not a regular file"));
    }
    let publish = |source: &Path| {
        let open = open.lock().unwrap_or_else(|e| e.into_inner());
        if !*open {
            return Err(io::Error::new(
                ErrorKind::Interrupted,
                "download context ended",
            ));
        }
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
            fs::hard_link(source, target)
        }
    };
    match publish(&source) {
        Err(e) if e.kind() == ErrorKind::CrossesDevices => {}
        result => return result,
    }
    let parent = target
        .parent()
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "save path has no parent"))?;
    let mut copying = tempfile::NamedTempFile::new_in(parent)?;
    io::copy(&mut file, &mut copying)?;
    copying.as_file().sync_all()?;
    publish(copying.path())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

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
                save(&staging, "guid", &target, replace, &Mutex::new(true))
                    .unwrap_err()
                    .kind(),
                ErrorKind::AlreadyExists
            );
            assert_eq!(fs::read(&original).unwrap(), b"original");
            assert!(fs::symlink_metadata(&target).unwrap().is_symlink());
        }
    }
}
