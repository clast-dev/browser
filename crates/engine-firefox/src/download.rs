//! The Firefox build: one unmodified Firefox release per Linux target,
//! downloaded from Mozilla once into a cache directory and checked against
//! the SHA-256 Mozilla publishes for it (`docs/firefox.md`). Bump the
//! version and every hash together.

use std::fs::{self, File};
use std::io::{self, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use sha2::{Digest, Sha256};

pub const FIREFOX_VERSION: &str = "161.0";
/// When that version shipped (2026-11-24, Unix seconds); bump with it.
const FIREFOX_RELEASED: u64 = 1_795_478_400;
/// A pin older than this warns. Mozilla ships every four weeks, so eight
/// weeks is two releases behind: the same window as Chromium's.
const UPDATE_WINDOW: Duration = Duration::from_secs(8 * 7 * 24 * 60 * 60);

/// The warning for a pin past its update window at `now` (Unix seconds),
/// or `None` while it is inside it. A stale pin warns, it never refuses.
fn staleness_warning(now: u64) -> Option<String> {
    let age = now.saturating_sub(FIREFOX_RELEASED);
    if age <= UPDATE_WINDOW.as_secs() {
        return None;
    }
    let day = 24 * 60 * 60;
    Some(format!(
        "warning: Firefox {FIREFOX_VERSION} was released {} days ago, past its {}-day update window; \
         upgrade clast-browser for a newer build",
        age / day,
        UPDATE_WINDOW.as_secs() / day,
    ))
}

/// (Mozilla platform directory, SHA-256 of its `firefox-<version>.tar.xz`),
/// from the release's `SHA256SUMS`.
const PINNED: [(&str, &str); 2] = [
    (
        "linux-x86_64",
        "3e9b1e5132d7b53b1ad968c7300281e90e6a0ef57d0656b1516202d686d25733",
    ),
    (
        "linux-aarch64",
        "b3c2992292efc4a2f7ab6abe2de0ba6e15a482d41813e469c255a2528cacf10a",
    ),
];

/// This machine's Mozilla platform directory.
fn platform() -> io::Result<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => Ok("linux-x86_64"),
        ("linux", "aarch64") => Ok("linux-aarch64"),
        _ => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "the Firefox engine runs on Linux x86_64 and aarch64 only",
        )),
    }
}

fn url(platform: &str) -> String {
    format!(
        "https://archive.mozilla.org/pub/firefox/releases/{FIREFOX_VERSION}/{platform}/en-US/firefox-{FIREFOX_VERSION}.tar.xz"
    )
}

/// Writes the body of a URL to the file and returns its SHA-256 in hex.
type Fetch<'a> = &'a dyn Fn(&str, &mut File) -> io::Result<String>;

/// Path of the pinned build's executable in `cache_dir`, downloading and
/// verifying it if missing. Blocking; concurrent callers on one cache are
/// safe (each unpacks into its own temporary directory and the first
/// rename wins).
pub fn ensure_firefox(cache_dir: &Path) -> io::Result<PathBuf> {
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    if let Some(warning) = staleness_warning(now) {
        eprintln!("{warning}");
    }
    install(cache_dir, &download)
}

fn install(cache_dir: &Path, fetch: Fetch) -> io::Result<PathBuf> {
    let platform = platform()?;
    let sha256 = PINNED
        .iter()
        .find(|(p, _)| *p == platform)
        .map(|(_, sha)| *sha)
        .expect("every platform() has a pinned hash");
    let install = cache_dir.join(format!("firefox-{FIREFOX_VERSION}-{platform}"));
    let exe = install.join("firefox").join("firefox");
    if exe.is_file() {
        return Ok(exe);
    }
    fs::create_dir_all(cache_dir)?;

    let url = url(platform);
    let mut archive = tempfile::tempfile_in(cache_dir)?;
    let digest = fetch(&url, &mut archive)?;
    if digest != sha256 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{url}: sha256 {digest}, expected {sha256}"),
        ));
    }
    archive.rewind()?;

    let staging = tempfile::tempdir_in(cache_dir)?;
    let xz = lzma_rust2::XzReader::new(io::BufReader::new(archive), false);
    tar::Archive::new(xz).unpack(staging.path())?;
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
        .timeout_global(Some(Duration::from_secs(900)))
        .timeout_connect(Some(Duration::from_secs(30)))
        .timeout_recv_response(Some(Duration::from_secs(60)))
        // Total budget for the ~90 MB body, not a per-read idle timeout.
        .timeout_recv_body(Some(Duration::from_secs(600)))
        .build()
        .into();
    let response = agent
        .get(url)
        .call()
        .map_err(|e| io::Error::other(format!("{url}: {e}")))?;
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
    Ok(hex(&hasher.finalize()))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    /// A tar.xz holding a stand-in `firefox/firefox`.
    fn fake_build() -> Vec<u8> {
        let mut tar = tar::Builder::new(Vec::new());
        let body = b"#!/bin/sh\n";
        let mut header = tar::Header::new_gnu();
        header.set_size(body.len() as u64);
        header.set_mode(0o755);
        header.set_cksum();
        tar.append_data(&mut header, "firefox/firefox", &body[..])
            .unwrap();
        let tar = tar.into_inner().unwrap();
        let mut xz =
            lzma_rust2::XzWriter::new(Vec::new(), lzma_rust2::XzOptions::default()).unwrap();
        xz.write_all(&tar).unwrap();
        xz.finish().unwrap()
    }

    fn serve(bytes: Vec<u8>) -> impl Fn(&str, &mut File) -> io::Result<String> {
        move |_, out| {
            out.write_all(&bytes)?;
            Ok(hex(&Sha256::digest(&bytes)))
        }
    }

    #[test]
    fn a_build_whose_hash_differs_from_the_pinned_one_is_refused() {
        let cache = tempfile::tempdir().unwrap();
        let err = install(cache.path(), &serve(fake_build())).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{err}");
        assert!(err.to_string().contains("expected"), "{err}");
        let left: Vec<_> = fs::read_dir(cache.path()).unwrap().collect();
        assert!(left.is_empty(), "nothing is installed: {left:?}");
    }

    #[test]
    fn a_matching_build_is_unpacked_once_and_then_used_offline() {
        let cache = tempfile::tempdir().unwrap();
        let bytes = fake_build();
        let digest = hex(&Sha256::digest(&bytes));
        // Stand in the pinned hash: serve the fake build under it.
        let lying = move |url: &str, out: &mut File| {
            serve(bytes.clone())(url, out)?;
            let platform = platform()?;
            let pinned = PINNED.iter().find(|(p, _)| *p == platform).unwrap().1;
            assert_ne!(digest, pinned);
            Ok(pinned.to_owned())
        };
        let exe = install(cache.path(), &lying).unwrap();
        assert!(exe.ends_with("firefox/firefox"), "{}", exe.display());
        assert_eq!(fs::read(&exe).unwrap(), b"#!/bin/sh\n");
        let offline = |url: &str, _: &mut File| -> io::Result<String> {
            Err(io::Error::other(format!("{url}: network is unreachable")))
        };
        assert_eq!(install(cache.path(), &offline).unwrap(), exe);
    }

    #[test]
    fn a_pin_warns_only_past_its_update_window() {
        let window = UPDATE_WINDOW.as_secs();
        assert_eq!(staleness_warning(FIREFOX_RELEASED), None);
        assert_eq!(staleness_warning(FIREFOX_RELEASED + window), None);
        let warning = staleness_warning(FIREFOX_RELEASED + window + 86_400 * 3).unwrap();
        assert!(warning.starts_with("warning: Firefox 161.0 was released 59 days ago"));
        assert!(warning.contains("56-day update window"), "{warning}");
        // A clock before the release is not stale.
        assert_eq!(staleness_warning(0), None);
    }

    #[test]
    fn the_url_is_mozillas_release_archive() {
        assert_eq!(
            url("linux-x86_64"),
            "https://archive.mozilla.org/pub/firefox/releases/161.0/linux-x86_64/en-US/firefox-161.0.tar.xz"
        );
    }
}
