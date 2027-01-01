//! Files and directories only this user can open.
//!
//! Unix sets the mode of each file and directory. On Windows a file takes
//! the access list of its directory, so [`create_private_dir`] is what keeps
//! a file private, and it refuses a directory other accounts can open.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

/// Marks a browser download for macOS's first-open check.
#[cfg(target_os = "macos")]
pub fn quarantine_download(file: &File) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    use std::time::{SystemTime, UNIX_EPOCH};

    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_secs();
    let value = format!("0081;{seconds:x};Clast Browser;");
    // SAFETY: the descriptor is live and both pointers are valid for the call.
    let status = unsafe {
        libc::fsetxattr(
            file.as_raw_fd(),
            c"com.apple.quarantine".as_ptr(),
            value.as_ptr().cast(),
            value.len(),
            0,
            0,
        )
    };
    if status == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Where the person keeps downloads, or `None` without a home.
#[cfg(windows)]
pub fn downloads_folder() -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::UI::Shell::{FOLDERID_Downloads, SHGetKnownFolderPath};

    let mut path = std::ptr::null_mut();
    // SAFETY: both pointers are valid for the call, and no token means this
    // user.
    let found =
        unsafe { SHGetKnownFolderPath(&FOLDERID_Downloads, 0, std::ptr::null_mut(), &mut path) };
    let folder = (found >= 0).then(|| {
        // SAFETY: on success it is a string that ends with a zero.
        let wide = unsafe {
            let length = (0..).take_while(|&at| *path.add(at) != 0).count();
            std::slice::from_raw_parts(path, length)
        };
        PathBuf::from(std::ffi::OsString::from_wide(wide))
    });
    // SAFETY: the caller frees the string, also after an error.
    unsafe { CoTaskMemFree(path.cast()) };
    folder
}

/// Where the person keeps downloads, or `None` without a home.
#[cfg(unix)]
pub fn downloads_folder() -> Option<PathBuf> {
    let home = std::env::home_dir().filter(|home| home.is_absolute())?;
    let config = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
    let config = config.filter(|config| config.is_absolute());
    let config = config.unwrap_or_else(|| home.join(".config"));
    let named = std::fs::read_to_string(config.join("user-dirs.dirs")).unwrap_or_default();
    Some(named_downloads(&home, &named).unwrap_or_else(|| home.join("Downloads")))
}

/// The folder a Linux desktop's `user-dirs.dirs` names for downloads, which
/// has the person's language: `XDG_DOWNLOAD_DIR="$HOME/Téléchargements"`.
#[cfg(unix)]
fn named_downloads(home: &Path, user_dirs: &str) -> Option<PathBuf> {
    let mut lines = user_dirs.lines();
    let value = lines.find_map(|line| line.trim().strip_prefix("XDG_DOWNLOAD_DIR="))?;
    let value = value.trim().strip_prefix('"')?.strip_suffix('"')?;
    let folder = match value.strip_prefix("$HOME") {
        Some(below) => home.join(below.trim_start_matches('/')),
        None => PathBuf::from(value),
    };
    folder.is_absolute().then_some(folder)
}

/// How many bytes this user can still write to the disk that has `path`.
#[cfg(unix)]
pub fn free_space(path: &Path) -> io::Result<u64> {
    use std::os::unix::ffi::OsStrExt;
    // The Mac's `statvfs` counts blocks in 32 bits, too few for a large disk.
    #[cfg(target_os = "macos")]
    use libc::statfs as stat;
    #[cfg(not(target_os = "macos"))]
    use libc::statvfs as stat;

    let path = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    let mut found = std::mem::MaybeUninit::<stat>::uninit();
    // SAFETY: both pointers are valid for the call.
    if unsafe { stat(path.as_ptr(), found.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the call filled it.
    let found = unsafe { found.assume_init() };
    #[cfg(target_os = "macos")]
    let block = found.f_bsize;
    #[cfg(not(target_os = "macos"))]
    let block = found.f_frsize;
    #[allow(clippy::unnecessary_cast)]
    Ok((found.f_bavail as u64).saturating_mul(block as u64))
}

/// How many bytes this user can still write to the disk that has `path`.
#[cfg(windows)]
pub fn free_space(path: &Path) -> io::Result<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

    let path: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut free = 0;
    let none = std::ptr::null_mut();
    // SAFETY: the path ends with a zero and `free` outlives the call.
    match unsafe { GetDiskFreeSpaceExW(path.as_ptr(), &mut free, none, none) } {
        0 => Err(io::Error::last_os_error()),
        _ => Ok(free),
    }
}

/// Whether a failed hard link can mean the volume cannot create links.
pub fn hard_link_unavailable(error: &io::Error) -> bool {
    if error.kind() == io::ErrorKind::Unsupported {
        return true;
    }
    #[cfg(target_os = "linux")]
    {
        // Linux reports EPERM when the filesystem has no link operation.
        error.raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{ERROR_INVALID_FUNCTION, ERROR_NOT_SUPPORTED};

        matches!(
            error.raw_os_error().map(|code| code as u32),
            Some(ERROR_INVALID_FUNCTION | ERROR_NOT_SUPPORTED)
        )
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    false
}

pub trait Private {
    /// A file this creates is only this user's: mode 0600 on Unix. On
    /// Windows it must be in a [`create_private_dir`] directory.
    fn private(&mut self) -> &mut Self;
    /// Opens `path`, refusing a symlink there.
    fn open_no_follow(&mut self, path: &Path) -> io::Result<File>;
}

#[cfg(unix)]
impl Private for OpenOptions {
    fn private(&mut self) -> &mut Self {
        std::os::unix::fs::OpenOptionsExt::mode(self, 0o600)
    }

    fn open_no_follow(&mut self, path: &Path) -> io::Result<File> {
        std::os::unix::fs::OpenOptionsExt::custom_flags(self, libc::O_NOFOLLOW).open(path)
    }
}

/// Creates `dir` and its missing parents, mode 0700.
#[cfg(unix)]
pub fn create_private_dir(dir: &Path) -> io::Result<()> {
    std::os::unix::fs::DirBuilderExt::mode(&mut std::fs::DirBuilder::new(), 0o700)
        .recursive(true)
        .create(dir)
}

/// Call before writing a secret to a new [`Private::private`] file. Unix set
/// its mode as it was made. Windows gave it the access list of whatever
/// directory the path named then, which this checks on the open file.
#[cfg(unix)]
pub fn check_private(_: &File) -> io::Result<()> {
    Ok(())
}

/// Fails unless `file` is a regular file of this user that no other can
/// open: call before trusting a secret read from it.
#[cfg(unix)]
pub fn check_unshared(file: &File) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt as _;
    let meta = file.metadata()?;
    // SAFETY: geteuid has no preconditions.
    let user = unsafe { libc::geteuid() };
    if meta.is_file() && meta.uid() == user && meta.mode() & 0o077 == 0 {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::PermissionDenied,
        "another account can open the file, or owns it",
    ))
}

/// Whether `dir` is a real directory this user owns, not a symlink to one.
#[cfg(unix)]
pub fn is_own_dir(dir: &Path) -> io::Result<bool> {
    let meta = std::fs::symlink_metadata(dir)?;
    // SAFETY: geteuid has no preconditions.
    let user = unsafe { libc::geteuid() };
    Ok(meta.is_dir() && std::os::unix::fs::MetadataExt::uid(&meta) == user)
}

/// [`is_own_dir`], and closed to every other account.
#[cfg(unix)]
pub fn is_private_dir(dir: &Path) -> io::Result<bool> {
    let mode = std::os::unix::fs::MetadataExt::mode(&std::fs::symlink_metadata(dir)?);
    Ok(is_own_dir(dir)? && mode & 0o077 == 0)
}

/// Opens the empty file `path`, made for this user, for one holder: `None`
/// while there is another. A process started with the open file holds it too,
/// also when this one is gone.
#[cfg(unix)]
pub fn open_alone(path: &Path) -> io::Result<Option<File>> {
    let mut options = OpenOptions::new();
    options.create(true).truncate(false).write(true).private();
    let file = options.open(path)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => Err(e),
    }
}

/// As on Unix. A lock would go with the process that took it, so the open
/// file itself refuses others.
#[cfg(windows)]
pub fn open_alone(path: &Path) -> io::Result<Option<File>> {
    use windows_sys::Win32::Foundation::ERROR_SHARING_VIOLATION;
    let mut options = OpenOptions::new();
    options.create(true).truncate(false).write(true);
    std::os::windows::fs::OpenOptionsExt::share_mode(&mut options, 0);
    match options.open(path) {
        Ok(file) => Ok(Some(file)),
        Err(e) if e.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32) => Ok(None),
        Err(e) => Err(e),
    }
}

#[cfg(windows)]
impl Private for OpenOptions {
    fn private(&mut self) -> &mut Self {
        self
    }

    fn open_no_follow(&mut self, path: &Path) -> io::Result<File> {
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        // Opens a link itself instead of its target.
        let file =
            std::os::windows::fs::OpenOptionsExt::custom_flags(self, FILE_FLAG_OPEN_REPARSE_POINT)
                .open(path)?;
        if file.metadata()?.is_symlink() {
            return Err(io::Error::other(format!("{} is a link", path.display())));
        }
        Ok(file)
    }
}

/// Creates `dir` with an access list for this user, administrators and the
/// system, and its missing parents. Refuses a directory that another account
/// can open: one that was there, or any on a file system without access lists,
/// such as FAT.
#[cfg(windows)]
pub fn create_private_dir(dir: &Path) -> io::Result<()> {
    if let Some(parent) = dir.parent() {
        std::fs::create_dir_all(parent)?;
    }
    match crate::security::create_dir(dir) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        created => created?,
    }
    refuse(crate::security::stranger(dir)?, &dir.display().to_string())
}

#[cfg(windows)]
pub fn check_private(file: &File) -> io::Result<()> {
    refuse(crate::security::stranger_to(file)?, "the new file")
}

#[cfg(windows)]
pub fn check_unshared(file: &File) -> io::Result<()> {
    match file.metadata()?.is_file() {
        true => refuse(crate::security::stranger_to(file)?, "the file"),
        false => Err(io::Error::other("not a file")),
    }
}

#[cfg(windows)]
fn refuse(stranger: Option<String>, what: &str) -> io::Result<()> {
    let Some(who) = stranger else { return Ok(()) };
    Err(io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("{what} is open to another account ({who}); use a directory only you can open"),
    ))
}

/// Whether `dir` is a real directory only this user can open, not a link.
#[cfg(windows)]
pub fn is_own_dir(dir: &Path) -> io::Result<bool> {
    let real = std::fs::symlink_metadata(dir)?.is_dir();
    Ok(real && crate::security::stranger(dir)?.is_none())
}

/// [`is_own_dir`], which here is closed to every other account.
#[cfg(windows)]
pub fn is_private_dir(dir: &Path) -> io::Result<bool> {
    is_own_dir(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_opened_alone_has_one_holder() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lock");
        let held = open_alone(&path).unwrap().expect("nobody has it");
        assert!(open_alone(&path).unwrap().is_none());
        let shared = held.try_clone().unwrap();
        drop(held);
        assert!(open_alone(&path).unwrap().is_none(), "one is still open");
        drop(shared);
        // A process that a test beside this one starts has a copy of the open
        // file until it runs its own program.
        let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while open_alone(&path).unwrap().is_none() {
            assert!(std::time::Instant::now() < until, "nobody has it any more");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    fn a_private_dir_is_made_once_and_is_ours() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("a").join("b");
        create_private_dir(&dir).unwrap();
        create_private_dir(&dir).unwrap();
        assert!(is_own_dir(&dir).unwrap());
        let mut options = OpenOptions::new();
        options.write(true).create_new(true).private();
        options.open_no_follow(&dir.join("file")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = |path: &Path| path.metadata().unwrap().permissions().mode() & 0o777;
            assert_eq!((mode(&dir), mode(&dir.join("file"))), (0o700, 0o600));
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_desktop_names_the_folder_for_downloads() {
        let home = Path::new("/home/ada");
        let named = |line: &str| named_downloads(home, &format!("# made by a tool\n{line}\n"));
        let below = named(r#"XDG_DOWNLOAD_DIR="$HOME/Téléchargements""#);
        assert_eq!(below, Some(home.join("Téléchargements")));
        let elsewhere = named(r#"XDG_DOWNLOAD_DIR="/mnt/files""#);
        assert_eq!(elsewhere, Some("/mnt/files".into()));
        assert_eq!(named(r#"XDG_DOWNLOAD_DIR="Downloads""#), None);
        assert_eq!(named(r#"XDG_MUSIC_DIR="$HOME/Music""#), None);
    }

    #[cfg(windows)]
    #[test]
    fn windows_names_a_folder_for_downloads() {
        let folder = downloads_folder().unwrap();
        assert!(folder.is_absolute(), "{folder:?}");
    }

    /// `S-1-1-0` is everyone.
    #[cfg(windows)]
    #[test]
    fn a_dir_open_to_everyone_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("shared");
        std::fs::create_dir(&dir).unwrap();
        let granted = std::process::Command::new("icacls")
            .arg(&dir)
            .args(["/grant", "*S-1-1-0:(OI)(CI)R"])
            .output()
            .unwrap();
        assert!(granted.status.success(), "{granted:?}");
        let refused = create_private_dir(&dir).unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::PermissionDenied);
        assert!(refused.to_string().contains("S-1-1-0"), "{refused}");
        assert!(!is_own_dir(&dir).unwrap());
        let open = File::create(dir.join("secret")).unwrap();
        assert!(check_private(&open).is_err());
        let private = root.path().join("private");
        create_private_dir(&private).unwrap();
        check_private(&File::create(private.join("secret")).unwrap()).unwrap();
    }
}
