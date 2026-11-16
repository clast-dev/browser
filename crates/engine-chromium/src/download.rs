//! The pinned Chromium build: one `chrome-headless-shell` version from Chrome
//! for Testing per target, downloaded once into a cache directory and checked
//! against the SHA-256 recorded here. Bump the version and every hash together.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

pub const CHROME_VERSION: &str = "157.0.8103.78";

/// (Chrome for Testing platform, SHA-256 of its chrome-headless-shell zip).
fn pinned() -> Option<(&'static str, &'static str)> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => Some((
            "linux64",
            "f90329720fb61e5a76da9b6b509b6ad12a484c9c5df0359403e935177c6d153a",
        )),
        ("linux", "aarch64") => Some((
            "linux-arm64",
            "912fbf877e53de34d7b3cca5104f3b95607d41bd35412ccc6cd2a599ff0c0dbf",
        )),
        ("macos", "aarch64") => Some((
            "mac-arm64",
            "17bf66d53c1b1104dcb641c5b331cd4ac5d200c778f5feed0934a0b92deaf8d6",
        )),
        ("macos", "x86_64") => Some((
            "mac-x64",
            "f1a6a9561eaf1f409849538de663695d36d72fbf1ebca4d42e47c7b5f2a157f3",
        )),
        _ => None,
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

/// Path of the pinned executable, downloading and verifying it if missing.
/// Blocking; concurrent callers on one cache directory are safe (each unpacks
/// into its own temporary directory and the first rename wins).
pub fn ensure_chrome(cache_dir: &Path) -> io::Result<PathBuf> {
    let (platform, sha256) = pinned().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::Unsupported,
            "no pinned chrome-headless-shell for this platform",
        )
    })?;
    let install = cache_dir.join(format!("chrome-headless-shell-{CHROME_VERSION}-{platform}"));
    let exe = install
        .join(format!("chrome-headless-shell-{platform}"))
        .join("chrome-headless-shell");
    if exe.is_file() {
        return Ok(exe);
    }
    fs::create_dir_all(cache_dir)?;

    let url = format!(
        "https://storage.googleapis.com/chrome-for-testing-public/{CHROME_VERSION}/{platform}/chrome-headless-shell-{platform}.zip"
    );
    let mut archive = tempfile::tempfile_in(cache_dir)?;
    let digest = download(&url, &mut archive)?;
    if digest != sha256 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{url}: sha256 {digest}, pinned {sha256}"),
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

fn download(url: &str, out: &mut File) -> io::Result<String> {
    // A stalled download must fail rather than hang startup.
    let agent: ureq::Agent = ureq::Agent::config_builder()
        // Overall cap, covering DNS and sending as well.
        .timeout_global(Some(std::time::Duration::from_secs(900)))
        .timeout_connect(Some(std::time::Duration::from_secs(30)))
        .timeout_recv_response(Some(std::time::Duration::from_secs(60)))
        // Total budget for the ~130 MB body, not a per-read idle timeout.
        .timeout_recv_body(Some(std::time::Duration::from_secs(600)))
        .build()
        .into();
    let response = agent.get(url).call().map_err(io::Error::other)?;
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
    Ok(hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}
