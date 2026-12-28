//! The Chromium build: one `chrome-headless-shell` version from Chrome for
//! Testing per target, downloaded once into a cache directory and checked
//! against its SHA-256. The pinned build below is used until
//! `clast-browserd --update` installs a newer one from a signed release
//! manifest (`release.rs`). Bump the version, its date and every hash together.

use std::fs::{self, File, TryLockError};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use sha2::{Digest, Sha256};

use crate::release::{self, Build, RELEASE_KEYS, Release};

pub const CHROME_VERSION: &str = "157.0.8103.78";

/// When the pinned version became Stable (2026-11-16, Unix seconds).
const CHROME_RELEASED_AT: u64 = 1_794_787_200;

/// (Chrome for Testing platform, SHA-256 of its chrome-headless-shell zip).
const PINNED: [(&str, &str); 5] = [
    (
        "linux64",
        "f90329720fb61e5a76da9b6b509b6ad12a484c9c5df0359403e935177c6d153a",
    ),
    (
        "linux-arm64",
        "912fbf877e53de34d7b3cca5104f3b95607d41bd35412ccc6cd2a599ff0c0dbf",
    ),
    (
        "mac-arm64",
        "17bf66d53c1b1104dcb641c5b331cd4ac5d200c778f5feed0934a0b92deaf8d6",
    ),
    (
        "mac-x64",
        "f1a6a9561eaf1f409849538de663695d36d72fbf1ebca4d42e47c7b5f2a157f3",
    ),
    (
        "win64",
        "2138c1583d25d6f3abec5269943b2f430207d87a539895aa9e90cc4697ec0e1f",
    ),
];

/// The browser in a build's directory.
const EXECUTABLE: &str = if cfg!(windows) {
    "chrome-headless-shell.exe"
} else {
    "chrome-headless-shell"
};

/// The verified release `--update` last installed for this platform, cached
/// as the base64 signature on the first line and the manifest's exact bytes
/// after it. One file per platform, so targets sharing a cache (Rosetta, a
/// mounted cache) cannot overwrite each other's record.
fn cached_release_path(cache_dir: &Path) -> PathBuf {
    let platform = platform().unwrap_or("unknown");
    cache_dir.join(format!("release-{platform}.signed"))
}

/// Largest manifest or signature `--update` reads.
const MAX_MANIFEST: u64 = 1 << 20;

/// This machine's Chrome for Testing platform.
fn platform() -> io::Result<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => Ok("linux64"),
        ("linux", "aarch64") => Ok("linux-arm64"),
        ("macos", "aarch64") => Ok("mac-arm64"),
        ("macos", "x86_64") => Ok("mac-x64"),
        ("windows", "x86_64") => Ok("win64"),
        _ => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "no chrome-headless-shell build for this platform",
        )),
    }
}

fn pinned_release() -> Release {
    let builds = PINNED.iter().map(|&(platform, sha256)| {
        let url = format!(
            "https://storage.googleapis.com/chrome-for-testing-public/{CHROME_VERSION}/{platform}/chrome-headless-shell-{platform}.zip"
        );
        (platform.to_owned(), Build { url, sha256: sha256.to_owned() })
    });
    Release {
        version: CHROME_VERSION.to_owned(),
        released_at: CHROME_RELEASED_AT,
        builds: builds.collect(),
    }
}

/// Default cache: `$CLAST_BROWSER_CACHE`, else the user cache directory.
pub fn default_cache_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("CLAST_BROWSER_CACHE") {
        return dir.into();
    }
    let base = match std::env::var_os("XDG_CACHE_HOME") {
        Some(x) => PathBuf::from(x),
        None if cfg!(windows) => {
            let local = std::env::var_os("LOCALAPPDATA").unwrap_or_else(|| ".".into());
            return PathBuf::from(local).join("clast-browser\\cache");
        }
        None => {
            let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_else(|| ".".into()));
            if cfg!(target_os = "macos") {
                home.join("Library/Caches")
            } else {
                home.join(".cache")
            }
        }
    };
    base.join("clast-browser")
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Path of the current build's executable, downloading and verifying it if
/// missing. Concurrent callers sharing a cache wait for one installer per
/// build. Never fetches a manifest, so an installed build starts offline; a
/// build past its update window only warns.
pub fn ensure_chrome(cache_dir: &Path) -> io::Result<PathBuf> {
    hold_chrome(cache_dir).map(|held| held.exe)
}

/// A build a process is running from. While it lives, `--update` does not
/// prune that build from the cache.
#[derive(Debug)]
pub struct HeldChrome {
    pub exe: PathBuf,
    /// `None` for a cache this process cannot write, which nothing here
    /// can prune either, or an executable outside the cache.
    _in_use: Option<File>,
}

/// Holds an explicitly given executable (`--chrome`) like [`hold_chrome`]
/// when it resolves into one of this platform's builds in `cache_dir`, such
/// as the path `--install` printed. Any other executable is not ours to
/// prune and is returned unheld.
pub fn hold_chrome_at(cache_dir: &Path, exe: &Path) -> io::Result<HeldChrome> {
    let unheld = || HeldChrome {
        exe: exe.to_owned(),
        _in_use: None,
    };
    let (Ok(real_exe), Ok(real_cache)) = (exe.canonicalize(), cache_dir.canonicalize()) else {
        return Ok(unheld());
    };
    let Some(build) = real_exe
        .strip_prefix(&real_cache)
        .ok()
        .and_then(|rest| rest.components().next())
        .and_then(|c| c.as_os_str().to_str())
        .filter(|name| platform().is_ok_and(|p| build_version(name, p).is_some()))
    else {
        return Ok(unheld());
    };
    let in_use = lock_in_use(&real_cache.join(build))?;
    // A prune may have removed it just before the lock was taken.
    if !real_exe.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("{} was removed by an update", exe.display()),
        ));
    }
    Ok(HeldChrome {
        exe: exe.to_owned(),
        _in_use: in_use,
    })
}

/// [`ensure_chrome`], keeping the build marked in use until the returned
/// value is dropped. A daemon that may relaunch Chromium later holds it for
/// its whole run.
pub fn hold_chrome(cache_dir: &Path) -> io::Result<HeldChrome> {
    hold_chrome_reporting(cache_dir, &|_, _| {})
}

/// [`hold_chrome`], calling `progress` with the bytes downloaded so far and
/// the download's size when the server sent one.
pub fn hold_chrome_reporting(
    cache_dir: &Path,
    progress: &dyn Fn(u64, Option<u64>),
) -> io::Result<HeldChrome> {
    let fetch = |url: &str, out: &mut File| download_reporting(url, out, progress);
    let (held, warning) = ensure_reporting(cache_dir, RELEASE_KEYS, &fetch, progress, now_unix())?;
    if let Some(warning) = warning {
        eprintln!("{warning}");
    }
    Ok(held)
}

/// [`hold_chrome`] with its keys, network and clock passed in: the held
/// build and the staleness warning to print, if any.
#[cfg(test)]
pub(crate) fn ensure(
    cache_dir: &Path,
    keys: &[[u8; 32]],
    fetch: Fetch,
    now: u64,
) -> io::Result<(HeldChrome, Option<String>)> {
    ensure_reporting(cache_dir, keys, fetch, &|_, _| {}, now)
}

fn ensure_reporting(
    cache_dir: &Path,
    keys: &[[u8; 32]],
    fetch: Fetch,
    progress: &dyn Fn(u64, Option<u64>),
    now: u64,
) -> io::Result<(HeldChrome, Option<String>)> {
    fs::create_dir_all(cache_dir)?;
    loop {
        let release = current_release(cache_dir, keys);
        let (_, install_dir, exe) = platform_build(cache_dir, &release)?;
        let in_use = lock_in_use(&install_dir)?;
        // A prune may have removed this superseded build before the lock
        // was taken; the next pass picks the newer current one. Only the
        // pinned build is downloaded when missing.
        if release.version != CHROME_VERSION && !exe.is_file() {
            continue;
        }
        let exe = install(cache_dir, &release, fetch, progress)?;
        let warning = release::staleness_warning(&release, now, !keys.is_empty());
        return Ok((
            HeldChrome {
                exe,
                _in_use: in_use,
            },
            warning,
        ));
    }
}

/// What `--update` did.
#[derive(Debug, PartialEq, Eq)]
pub enum UpdateOutcome {
    /// Installed this newer version; the next start uses it.
    Updated { version: String, exe: PathBuf },
    /// The manifest offers nothing newer than this installed version.
    UpToDate { version: String },
}

/// Fetches the signed manifest at `manifest_url` (signature at
/// `<manifest_url>.sig`) and installs its build when it is newer than the
/// current one. A manifest or zip that fails verification changes nothing.
pub fn update_chrome(cache_dir: &Path, manifest_url: &str) -> io::Result<UpdateOutcome> {
    if RELEASE_KEYS.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "this build trusts no release signing key, so it cannot update",
        ));
    }
    let manifest = fetch_small(manifest_url)?;
    let signature = fetch_small(&format!("{manifest_url}.sig"))?;
    apply_update(cache_dir, &manifest, &signature, RELEASE_KEYS, &download)
}

/// Downloads `url` into the file and returns the lowercase hex SHA-256.
type Fetch<'a> = &'a dyn Fn(&str, &mut File) -> io::Result<String>;

/// The signed cached release when it verifies, is newer than the pinned one
/// and this platform's build of it is installed; otherwise the pinned
/// release. Requiring the install keeps a start offline even when another
/// target sharing the cache (Rosetta, a mounted cache) recorded the update.
/// A cached manifest that fails verification is ignored with a warning.
fn current_release(cache_dir: &Path, keys: &[[u8; 32]]) -> Release {
    let pinned = pinned_release();
    let path = cached_release_path(cache_dir);
    let read = File::open(&path).and_then(|file| {
        let mut bytes = Vec::new();
        // Signature line plus manifest; anything longer is not ours.
        file.take(2 * MAX_MANIFEST + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > 2 * MAX_MANIFEST {
            return Err(invalid_data("larger than any release manifest"));
        }
        Ok(bytes)
    });
    let cached = match read {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return pinned,
        Err(e) => {
            eprintln!("warning: {}: {e}; using the pinned build", path.display());
            return pinned;
        }
    };
    let (signature, manifest) = cached.split_at(
        cached
            .iter()
            .position(|&b| b == b'\n')
            .unwrap_or(cached.len()),
    );
    let manifest = manifest.get(1..).unwrap_or_default();
    match release::verify(manifest, signature, keys) {
        Ok(release)
            if release::version_key(&release.version) > release::version_key(&pinned.version)
                && exe_path(cache_dir, &release).is_ok_and(|exe| exe.is_file()) =>
        {
            release
        }
        Ok(_) => pinned,
        Err(e) => {
            eprintln!("warning: {}: {e}; using the pinned build", path.display());
            pinned
        }
    }
}

fn apply_update(
    cache_dir: &Path,
    manifest: &[u8],
    signature: &[u8],
    keys: &[[u8; 32]],
    fetch: Fetch,
) -> io::Result<UpdateOutcome> {
    let offered = release::verify(manifest, signature, keys)?;
    // One update at a time per cache, so two runs cannot both pass the
    // version check and leave the older release recorded last.
    fs::create_dir_all(cache_dir)?;
    let update = open_lock(&cache_dir.join("update.lock"))?;
    update.lock()?;
    let current = current_release(cache_dir, keys);
    if release::version_key(&offered.version) <= release::version_key(&current.version) {
        // Retries builds an earlier prune skipped while they were in use.
        prune(cache_dir, &current.version);
        return Ok(UpdateOutcome::UpToDate {
            version: current.version,
        });
    }
    let exe = install(cache_dir, &offered, fetch, &|_, _| {})?;
    // Record the release only once its build is in place, so a failed
    // install leaves the previous one current.
    let mut cached = tempfile::NamedTempFile::new_in(cache_dir)?;
    cached.write_all(signature.trim_ascii())?;
    cached.write_all(b"\n")?;
    cached.write_all(manifest)?;
    cached.as_file().sync_all()?;
    cached
        .persist(cached_release_path(cache_dir))
        .map_err(|e| e.error)?;
    prune(cache_dir, &offered.version);
    Ok(UpdateOutcome::Updated {
        version: offered.version,
        exe,
    })
}

fn invalid_data(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

/// The lock file `path`, created when missing. A lock taken on it is held
/// until the file is dropped.
fn open_lock(path: &Path) -> io::Result<File> {
    fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
}

/// The lock a process running from `install_dir` holds shared. It is never
/// deleted: a process may already have it open, and a lock on an unlinked
/// file would protect nothing.
fn in_use_path(install_dir: &Path) -> PathBuf {
    let mut name = install_dir.as_os_str().to_owned();
    name.push(".lock");
    name.into()
}

/// Blocks until `install_dir` is marked in use by this process. In a cache
/// this process cannot write, opens an existing lock read-only, or goes
/// without one: such a cache cannot be pruned by this user either.
fn lock_in_use(install_dir: &Path) -> io::Result<Option<File>> {
    let path = in_use_path(install_dir);
    let file = match open_lock(&path) {
        Err(e) if is_read_only(&e) => match File::open(&path) {
            Ok(file) => file,
            Err(_) => return Ok(None),
        },
        opened => opened?,
    };
    file.lock_shared()?;
    Ok(Some(file))
}

fn is_read_only(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem
    )
}

/// The version in a build directory name `chrome-headless-shell-<version>-<platform>`.
fn build_version<'n>(name: &'n str, platform: &str) -> Option<&'n str> {
    name.strip_prefix("chrome-headless-shell-")?
        .strip_suffix(platform)?
        .strip_suffix('-')
        .filter(|version| release::version_key(version).is_some())
}

/// Removes this platform's installed builds other than the pinned one and
/// `current`. Skips a build a running process holds ([`HeldChrome`]) and
/// leaves other platforms' builds alone. Called under `update.lock`; a build
/// it cannot remove only warns, since the update itself succeeded.
fn prune(cache_dir: &Path, current: &str) {
    let Ok(platform) = platform() else { return };
    let entries = match fs::read_dir(cache_dir) {
        Ok(entries) => entries,
        Err(e) => return eprintln!("warning: {}: {e}", cache_dir.display()),
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(version) = name.to_str().and_then(|n| build_version(n, platform)) else {
            continue;
        };
        let dir = entry.path();
        // Only a directory laid out the way `install` unpacks one (a
        // symlink is not followed).
        let unpacked = dir
            .join(format!("chrome-headless-shell-{platform}"))
            .join(EXECUTABLE);
        if version == CHROME_VERSION
            || version == current
            || !entry.file_type().is_ok_and(|t| t.is_dir())
            || !unpacked.is_file()
        {
            continue;
        }
        let removed = open_lock(&in_use_path(&dir)).and_then(|lock| match lock.try_lock() {
            Ok(()) => fs::remove_dir_all(&dir),
            // In use by a running process; a later update retries it.
            Err(TryLockError::WouldBlock) => Ok(()),
            Err(TryLockError::Error(e)) => Err(e),
        });
        if let Err(e) = removed {
            eprintln!("warning: could not remove {}: {e}", dir.display());
        }
    }
}

/// This platform's build of `release`, its install directory and its
/// executable inside that directory.
fn platform_build<'r>(
    cache_dir: &Path,
    release: &'r Release,
) -> io::Result<(&'r Build, PathBuf, PathBuf)> {
    let platform = platform()?;
    let build = release.builds.get(platform).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::Unsupported,
            format!("release {} has no {platform} build", release.version),
        )
    })?;
    let install = cache_dir.join(format!(
        "chrome-headless-shell-{}-{platform}",
        release.version
    ));
    let exe = install
        .join(format!("chrome-headless-shell-{platform}"))
        .join(EXECUTABLE);
    Ok((build, install, exe))
}

fn exe_path(cache_dir: &Path, release: &Release) -> io::Result<PathBuf> {
    platform_build(cache_dir, release).map(|(_, _, exe)| exe)
}

fn install(
    cache_dir: &Path,
    release: &Release,
    fetch: Fetch,
    progress: &dyn Fn(u64, Option<u64>),
) -> io::Result<PathBuf> {
    let (build, install, exe) = platform_build(cache_dir, release)?;
    if exe.is_file() {
        return Ok(exe);
    }
    fs::create_dir_all(cache_dir)?;

    // A caller can already hold the shared in-use lock or the update lock.
    // Serialize only installers of this build, then recheck after waiting.
    let mut lock_path = install.as_os_str().to_owned();
    lock_path.push(".install.lock");
    let installer = open_lock(Path::new(&lock_path))?;
    match installer.try_lock() {
        Ok(()) => {}
        Err(fs::TryLockError::WouldBlock) => {
            // Report that an install is already underway before blocking so
            // callers waiting on status can answer immediately (#924).
            progress(0, None);
            installer.lock()?;
        }
        Err(fs::TryLockError::Error(e)) => return Err(e),
    }
    if exe.is_file() {
        return Ok(exe);
    }

    let mut archive = tempfile::tempfile_in(cache_dir)?;
    let digest = fetch(&build.url, &mut archive)?;
    if digest != build.sha256 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{}: sha256 {digest}, expected {}", build.url, build.sha256),
        ));
    }

    let staging = tempfile::tempdir_in(cache_dir)?;
    zip::ZipArchive::new(archive)
        .and_then(|mut z| z.extract(staging.path()))
        .map_err(io::Error::other)?;
    match fs::rename(staging.path(), &install) {
        Ok(()) => {
            // The directory now lives at `install`; nothing left to clean.
            let _ = staging.keep();
        }
        Err(_) if exe.is_file() => {} // an older installer may not take the lock
        Err(e) => return Err(e),
    }
    if exe.is_file() {
        Ok(exe)
    } else {
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("{} missing after unpacking", exe.display()),
        ))
    }
}

fn agent() -> ureq::Agent {
    // A stalled download must fail rather than hang startup.
    ureq::Agent::config_builder()
        // Overall cap, covering DNS and sending as well.
        .timeout_global(Some(Duration::from_secs(900)))
        .timeout_connect(Some(Duration::from_secs(30)))
        .timeout_recv_response(Some(Duration::from_secs(60)))
        // Total budget for the ~130 MB body, not a per-read idle timeout.
        .timeout_recv_body(Some(Duration::from_secs(600)))
        .build()
        .into()
}

fn fetch_small(url: &str) -> io::Result<Vec<u8>> {
    agent()
        .get(url)
        .call()
        .map_err(|e| io::Error::other(format!("{url}: {e}")))?
        .into_body()
        .with_config()
        .limit(MAX_MANIFEST)
        .read_to_vec()
        .map_err(|e| io::Error::other(format!("{url}: {e}")))
}

fn download(url: &str, out: &mut File) -> io::Result<String> {
    download_reporting(url, out, &|_, _| {})
}

fn download_reporting(
    url: &str,
    out: &mut File,
    progress: &dyn Fn(u64, Option<u64>),
) -> io::Result<String> {
    // Tells the caller a download started, before the connection does.
    progress(0, None);
    let response = agent().get(url).call().map_err(io::Error::other)?;
    let body = response.into_body();
    let total = body.content_length();
    let mut body = body.into_reader();
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    let mut done = 0;
    loop {
        let n = body.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        out.write_all(&buf[..n])?;
        done += n as u64;
        progress(done, total);
    }
    out.flush()?;
    Ok(hex_digest(hasher))
}

fn hex_digest(hasher: Sha256) -> String {
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::release::tests::{key, manifest, sign};

    /// A zip holding a stand-in executable for this platform.
    fn fake_build() -> (Vec<u8>, String) {
        let platform = platform().unwrap();
        let mut zip = zip::ZipWriter::new(io::Cursor::new(Vec::new()));
        zip.start_file(
            format!("chrome-headless-shell-{platform}/{EXECUTABLE}"),
            zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored),
        )
        .unwrap();
        zip.write_all(b"#!/bin/sh\n").unwrap();
        let bytes = zip.finish().unwrap().into_inner();
        let mut hasher = Sha256::new();
        hasher.update(&bytes);
        (bytes, hex_digest(hasher))
    }

    fn serve(bytes: Vec<u8>) -> impl Fn(&str, &mut File) -> io::Result<String> {
        move |_, out| {
            out.write_all(&bytes)?;
            let mut hasher = Sha256::new();
            hasher.update(&bytes);
            Ok(hex_digest(hasher))
        }
    }

    fn offline(url: &str, _: &mut File) -> io::Result<String> {
        Err(io::Error::other(format!("{url}: network is unreachable")))
    }

    #[tokio::test]
    async fn concurrent_cold_installs_fetch_and_unpack_once() {
        use std::sync::Barrier;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;

        let cache = tempfile::tempdir().unwrap();
        let (zip, sha256) = fake_build();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/build.zip", listener.local_addr().unwrap());
        // Serve exactly one archive. Any second request will fail.
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            drop(listener);
            let mut lines = BufReader::new(&mut stream).lines();
            while let Some(line) = lines.next_line().await.unwrap() {
                if line.is_empty() {
                    break;
                }
            }
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                zip.len()
            );
            stream.write_all(header.as_bytes()).await.unwrap();
            stream.write_all(&zip).await.unwrap();
        });
        let mut release = pinned_release();
        *release.builds.get_mut(platform().unwrap()).unwrap() = Build { url, sha256 };
        let (_, directory, exe) = platform_build(cache.path(), &release).unwrap();
        let start = std::sync::Arc::new(Barrier::new(4));
        let mut callers = tokio::task::JoinSet::new();
        for _ in 0..4 {
            let start = start.clone();
            let path = cache.path().to_owned();
            let release = release.clone();
            callers.spawn_blocking(move || {
                start.wait();
                install(&path, &release, &download, &|_, _| {}).unwrap()
            });
        }
        while let Some(result) = callers.join_next().await {
            assert_eq!(result.unwrap(), exe);
        }
        server.await.unwrap();
        assert_eq!(fs::read(exe).unwrap(), b"#!/bin/sh\n");
        for entry in fs::read_dir(cache.path()).unwrap() {
            let path = entry.unwrap().path();
            assert!(!path.is_dir() || path == directory, "{}", path.display());
        }
    }

    #[test]
    fn waiting_for_another_installer_reports_progress_before_blocking() {
        let cache = tempfile::tempdir().unwrap();
        let release = pinned_release();
        let (_, install_dir, exe) = platform_build(cache.path(), &release).unwrap();
        let mut lock_path = install_dir.as_os_str().to_owned();
        lock_path.push(".install.lock");
        let held_lock = open_lock(Path::new(&lock_path)).unwrap();
        held_lock.lock().unwrap();

        let (tx, rx) = std::sync::mpsc::channel();
        let path = cache.path().to_owned();
        let waiter = std::thread::spawn(move || {
            let progress = move |done: u64, total: Option<u64>| {
                let _ = tx.send((done, total));
            };
            ensure_reporting(&path, &[], &offline, &progress, now_unix()).unwrap()
        });

        // Must report progress while the other installer still holds the lock.
        let reported = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("waiting installer did not report progress before blocking");
        assert_eq!(reported, (0, None));

        // Finish the simulated install and release the lock so the waiter reuses it.
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::write(&exe, "#!/bin/sh\n").unwrap();
        drop(held_lock);

        let (held, _) = waiter.join().unwrap();
        assert_eq!(held.exe, exe);
    }

    #[test]
    fn signed_update_installs_and_becomes_current() {
        let cache = tempfile::tempdir().unwrap();
        let signer = key(1);
        let keys = [signer.verifying_key().to_bytes()];
        let (zip, sha) = fake_build();
        let bytes = manifest("999.0.0.1", now_unix(), platform().unwrap(), &sha);

        let outcome = apply_update(
            cache.path(),
            &bytes,
            &sign(&signer, &bytes),
            &keys,
            &serve(zip),
        )
        .unwrap();
        let UpdateOutcome::Updated { version, exe } = outcome else {
            panic!("{outcome:?}")
        };
        assert_eq!(version, "999.0.0.1");
        assert!(exe.is_file());
        assert_eq!(current_release(cache.path(), &keys).version, "999.0.0.1");
        // Offering the same release again changes nothing.
        let again = apply_update(
            cache.path(),
            &bytes,
            &sign(&signer, &bytes),
            &keys,
            &offline,
        )
        .unwrap();
        assert_eq!(
            again,
            UpdateOutcome::UpToDate {
                version: "999.0.0.1".into()
            }
        );
    }

    #[test]
    fn tampered_or_unsigned_update_changes_nothing() {
        let cache = tempfile::tempdir().unwrap();
        let signer = key(1);
        let keys = [signer.verifying_key().to_bytes()];
        let (zip, sha) = fake_build();
        let platform = platform().unwrap();
        let bytes = manifest("999.0.0.1", now_unix(), platform, &sha);

        // Unsigned, and signed by a key this build does not trust.
        for signature in [Vec::new(), sign(&key(2), &bytes)] {
            assert!(
                apply_update(cache.path(), &bytes, &signature, &keys, &serve(zip.clone())).is_err()
            );
        }
        // A signed manifest whose zip was swapped for other bytes.
        let mut tampered = zip.clone();
        tampered.push(0);
        let err = apply_update(
            cache.path(),
            &bytes,
            &sign(&signer, &bytes),
            &keys,
            &serve(tampered),
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{err}");

        assert!(!cached_release_path(cache.path()).exists());
        assert!(
            !cache
                .path()
                .join(format!("chrome-headless-shell-999.0.0.1-{platform}"))
                .exists()
        );
        assert_eq!(current_release(cache.path(), &keys), pinned_release());
    }

    #[test]
    fn tampered_cached_manifest_falls_back_to_the_pinned_build() {
        let cache = tempfile::tempdir().unwrap();
        let signer = key(1);
        let keys = [signer.verifying_key().to_bytes()];
        let (zip, sha) = fake_build();
        let bytes = manifest("999.0.0.1", now_unix(), platform().unwrap(), &sha);
        apply_update(
            cache.path(),
            &bytes,
            &sign(&signer, &bytes),
            &keys,
            &serve(zip),
        )
        .unwrap();

        let path = cached_release_path(cache.path());
        let edited = String::from_utf8(fs::read(&path).unwrap())
            .unwrap()
            .replace("999.0.0.1", "999.0.0.2");
        fs::write(&path, edited).unwrap();
        assert_eq!(current_release(cache.path(), &keys), pinned_release());
    }

    #[test]
    fn older_signed_manifest_is_not_a_downgrade() {
        let cache = tempfile::tempdir().unwrap();
        let signer = key(1);
        let keys = [signer.verifying_key().to_bytes()];
        let bytes = manifest(
            "100.0.0.1",
            now_unix(),
            platform().unwrap(),
            &"0".repeat(64),
        );
        let outcome = apply_update(
            cache.path(),
            &bytes,
            &sign(&signer, &bytes),
            &keys,
            &offline,
        )
        .unwrap();
        assert_eq!(
            outcome,
            UpdateOutcome::UpToDate {
                version: CHROME_VERSION.into()
            }
        );
    }

    #[test]
    fn stale_installed_build_still_starts_offline() {
        let cache = tempfile::tempdir().unwrap();
        let signer = key(1);
        let keys = [signer.verifying_key().to_bytes()];
        let (zip, sha) = fake_build();
        // Released long before its update window ended.
        let bytes = manifest("999.0.0.1", 1_000, platform().unwrap(), &sha);
        apply_update(
            cache.path(),
            &bytes,
            &sign(&signer, &bytes),
            &keys,
            &serve(zip),
        )
        .unwrap();

        // The start path with no network: the installed build is used and
        // the warning is returned for printing, not raised as an error.
        let (held, warning) = ensure(cache.path(), &keys, &offline, now_unix()).unwrap();
        assert!(held.exe.ends_with(format!(
            "chrome-headless-shell-999.0.0.1-{0}/chrome-headless-shell-{0}/{EXECUTABLE}",
            platform().unwrap()
        )));
        let warning = warning.expect("past the update window");
        assert!(warning.contains("999.0.0.1"), "{warning}");
    }

    #[test]
    fn recorded_update_without_this_platforms_build_keeps_the_pinned_one() {
        // Another target sharing the cache recorded 999.0.0.1; this
        // platform's build of it was never installed here.
        let cache = tempfile::tempdir().unwrap();
        let signer = key(1);
        let keys = [signer.verifying_key().to_bytes()];
        let (zip, sha) = fake_build();
        let bytes = manifest("999.0.0.1", now_unix(), platform().unwrap(), &sha);
        let sig = sign(&signer, &bytes);
        apply_update(cache.path(), &bytes, &sig, &keys, &serve(zip.clone())).unwrap();
        fs::remove_dir_all(cache.path().join(format!(
            "chrome-headless-shell-999.0.0.1-{}",
            platform().unwrap()
        )))
        .unwrap();
        assert_eq!(current_release(cache.path(), &keys), pinned_release());

        // An update on this target installs its build and makes it current.
        let outcome = apply_update(cache.path(), &bytes, &sig, &keys, &serve(zip)).unwrap();
        assert!(
            matches!(outcome, UpdateOutcome::Updated { .. }),
            "{outcome:?}"
        );
    }

    #[test]
    fn update_finishing_after_a_newer_one_does_not_roll_it_back() {
        // The update lock serializes concurrent runs into this order.
        let cache = tempfile::tempdir().unwrap();
        let signer = key(1);
        let keys = [signer.verifying_key().to_bytes()];
        let (zip, sha) = fake_build();
        let newer = manifest("999.0.0.2", now_unix(), platform().unwrap(), &sha);
        let older = manifest("999.0.0.1", now_unix(), platform().unwrap(), &sha);
        apply_update(
            cache.path(),
            &newer,
            &sign(&signer, &newer),
            &keys,
            &serve(zip.clone()),
        )
        .unwrap();
        let outcome = apply_update(
            cache.path(),
            &older,
            &sign(&signer, &older),
            &keys,
            &serve(zip),
        )
        .unwrap();
        assert_eq!(
            outcome,
            UpdateOutcome::UpToDate {
                version: "999.0.0.2".into()
            }
        );
        assert_eq!(current_release(cache.path(), &keys).version, "999.0.0.2");
    }

    /// Applies a signed update to `version` served from a fake build.
    fn update_to(cache: &Path, version: &str) -> UpdateOutcome {
        let signer = key(1);
        let keys = [signer.verifying_key().to_bytes()];
        let (zip, sha) = fake_build();
        let bytes = manifest(version, now_unix(), platform().unwrap(), &sha);
        apply_update(cache, &bytes, &sign(&signer, &bytes), &keys, &serve(zip)).unwrap()
    }

    fn build_dir(cache: &Path, version: &str, platform: &str) -> PathBuf {
        cache.join(format!("chrome-headless-shell-{version}-{platform}"))
    }

    #[test]
    fn updates_prune_superseded_builds_but_keep_the_pinned_and_current_ones() {
        let cache = tempfile::tempdir().unwrap();
        let platform = platform().unwrap();
        let pinned = build_dir(cache.path(), CHROME_VERSION, platform);
        fs::create_dir_all(&pinned).unwrap();

        update_to(cache.path(), "999.0.0.1");
        update_to(cache.path(), "999.0.0.2");

        assert!(pinned.is_dir());
        assert!(build_dir(cache.path(), "999.0.0.2", platform).is_dir());
        let superseded = build_dir(cache.path(), "999.0.0.1", platform);
        assert!(!superseded.exists());
    }

    #[test]
    fn pruning_keeps_a_matching_name_that_is_not_an_unpacked_build() {
        let cache = tempfile::tempdir().unwrap();
        let theirs = build_dir(cache.path(), "1", platform().unwrap());
        fs::create_dir_all(&theirs).unwrap();
        fs::write(theirs.join("notes.txt"), "not a build").unwrap();

        update_to(cache.path(), "999.0.0.1");

        assert!(theirs.join("notes.txt").is_file());
    }

    #[test]
    fn an_explicit_chrome_path_into_the_cache_is_held() {
        let cache = tempfile::tempdir().unwrap();
        let UpdateOutcome::Updated { exe, .. } = update_to(cache.path(), "999.0.0.1") else {
            panic!("not installed")
        };
        // The daemon given `--chrome` with the path `--install` printed.
        let held = hold_chrome_at(cache.path(), &exe).unwrap();

        update_to(cache.path(), "999.0.0.2");
        assert!(held.exe.is_file(), "pruned while in use");

        // An executable outside the cache is used as given, unheld.
        let elsewhere = tempfile::NamedTempFile::new().unwrap();
        assert_eq!(
            hold_chrome_at(cache.path(), elsewhere.path()).unwrap().exe,
            elsewhere.path()
        );
    }

    #[test]
    fn a_lock_opened_before_a_prune_still_protects_a_reinstalled_build() {
        // An older clast-browserd with another pin opens its build's lock,
        // a newer one prunes that build, then the older one reinstalls it.
        let cache = tempfile::tempdir().unwrap();
        let platform = platform().unwrap();
        update_to(cache.path(), "999.0.0.1");
        let dir = build_dir(cache.path(), "999.0.0.1", platform);
        let opened_early = File::create(in_use_path(&dir)).unwrap();

        update_to(cache.path(), "999.0.0.2");
        assert!(!dir.exists());

        opened_early.lock_shared().unwrap();
        let unpacked = dir.join(format!("chrome-headless-shell-{platform}"));
        fs::create_dir_all(&unpacked).unwrap();
        fs::write(unpacked.join(EXECUTABLE), "#!/bin/sh\n").unwrap();

        update_to(cache.path(), "999.0.0.2");
        assert!(dir.is_dir(), "pruned while in use");
    }

    #[test]
    fn pruning_leaves_other_platforms_builds_alone() {
        let cache = tempfile::tempdir().unwrap();
        let other = PINNED
            .iter()
            .map(|&(p, _)| p)
            .find(|&p| p != platform().unwrap())
            .unwrap();
        let theirs = build_dir(cache.path(), "999.0.0.1", other);
        fs::create_dir_all(&theirs).unwrap();

        update_to(cache.path(), "999.0.0.1");
        update_to(cache.path(), "999.0.0.2");

        assert!(theirs.is_dir());
    }

    #[test]
    fn a_build_in_use_survives_pruning_until_released() {
        let cache = tempfile::tempdir().unwrap();
        let keys = [key(1).verifying_key().to_bytes()];
        update_to(cache.path(), "999.0.0.1");
        let (held, _) = ensure(cache.path(), &keys, &offline, now_unix()).unwrap();

        update_to(cache.path(), "999.0.0.2");
        assert!(held.exe.is_file(), "pruned while in use");

        // The next update run removes it once the daemon has let go.
        drop(held);
        assert_eq!(
            update_to(cache.path(), "999.0.0.2"),
            UpdateOutcome::UpToDate {
                version: "999.0.0.2".into()
            }
        );
        assert!(!build_dir(cache.path(), "999.0.0.1", platform().unwrap()).exists());
    }

    #[test]
    fn oversized_cached_manifest_is_ignored() {
        let cache = tempfile::tempdir().unwrap();
        let path = cached_release_path(cache.path());
        File::create(&path)
            .unwrap()
            .set_len(2 * MAX_MANIFEST + 1)
            .unwrap();
        assert_eq!(
            current_release(cache.path(), &[key(1).verifying_key().to_bytes()]),
            pinned_release()
        );
    }

    #[test]
    fn pinned_release_covers_every_platform_and_is_well_formed() {
        let release = pinned_release();
        assert!(platform().is_ok_and(|p| release.builds.contains_key(p)));
        assert!(release::version_key(&release.version).is_some());
        assert_eq!(release.builds.len(), PINNED.len());
    }
}
