//! The Chromium build: one `chrome-headless-shell` version from Chrome for
//! Testing per target, downloaded once into a cache directory and checked
//! against its SHA-256. The pinned build below is used until
//! `clast-browserd --update` installs a newer one from a signed release
//! manifest (`release.rs`). Bump the version, its date and every hash together.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use sha2::{Digest, Sha256};

use crate::release::{self, Build, RELEASE_KEYS, Release};

pub const CHROME_VERSION: &str = "157.0.8103.78";

/// When the pinned version became Stable (2026-11-16, Unix seconds).
const CHROME_RELEASED_AT: u64 = 1_794_787_200;

/// (Chrome for Testing platform, SHA-256 of its chrome-headless-shell zip).
const PINNED: [(&str, &str); 4] = [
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
];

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
/// missing. Blocking; concurrent callers on one cache directory are safe
/// (each unpacks into its own temporary directory and the first rename
/// wins). Never fetches a manifest, so an installed build starts offline; a
/// build past its update window only warns.
pub fn ensure_chrome(cache_dir: &Path) -> io::Result<PathBuf> {
    let (exe, warning) = ensure(cache_dir, RELEASE_KEYS, &download, now_unix())?;
    if let Some(warning) = warning {
        eprintln!("{warning}");
    }
    Ok(exe)
}

/// [`ensure_chrome`] with its keys, network and clock passed in: the
/// executable and the staleness warning to print, if any.
pub(crate) fn ensure(
    cache_dir: &Path,
    keys: &[[u8; 32]],
    fetch: Fetch,
    now: u64,
) -> io::Result<(PathBuf, Option<String>)> {
    let release = current_release(cache_dir, keys);
    let exe = install(cache_dir, &release, fetch)?;
    Ok((
        exe,
        release::staleness_warning(&release, now, !keys.is_empty()),
    ))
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
    let _lock = lock_exclusive(&cache_dir.join("update.lock"))?;
    let current = current_release(cache_dir, keys);
    if release::version_key(&offered.version) <= release::version_key(&current.version) {
        return Ok(UpdateOutcome::UpToDate {
            version: current.version,
        });
    }
    let exe = install(cache_dir, &offered, fetch)?;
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
    Ok(UpdateOutcome::Updated {
        version: offered.version,
        exe,
    })
}

fn invalid_data(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

/// Blocks until this process holds an exclusive lock on `path`, released
/// when the returned file is dropped.
fn lock_exclusive(path: &Path) -> io::Result<File> {
    use std::os::fd::AsRawFd;
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)?;
    // SAFETY: flock on a file descriptor this function owns.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(file)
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
        .join("chrome-headless-shell");
    Ok((build, install, exe))
}

fn exe_path(cache_dir: &Path, release: &Release) -> io::Result<PathBuf> {
    platform_build(cache_dir, release).map(|(_, _, exe)| exe)
}

fn install(cache_dir: &Path, release: &Release, fetch: Fetch) -> io::Result<PathBuf> {
    let (build, install, exe) = platform_build(cache_dir, release)?;
    if exe.is_file() {
        return Ok(exe);
    }
    fs::create_dir_all(cache_dir)?;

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
        Err(_) if exe.is_file() => {} // another process won the race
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
    let response = agent().get(url).call().map_err(io::Error::other)?;
    let mut body = response.into_body().into_reader();
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = body.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        out.write_all(&buf[..n])?;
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
            format!("chrome-headless-shell-{platform}/chrome-headless-shell"),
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
        let (exe, warning) = ensure(cache.path(), &keys, &offline, now_unix()).unwrap();
        assert!(exe.ends_with(format!(
            "chrome-headless-shell-999.0.0.1-{0}/chrome-headless-shell-{0}/chrome-headless-shell",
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
