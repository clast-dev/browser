//! The Firefox build: one unmodified Firefox release per Linux target,
//! downloaded from Mozilla once into a cache directory and checked against
//! the SHA-256 Mozilla publishes for it (`docs/firefox.md`). Bump the
//! version and every hash together.

use std::fs::{self, File};
use std::io::{self, Read, Seek};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use sha2::{Digest, Sha256};

pub const FIREFOX_VERSION: &str = "161.0";
/// When that version shipped (2026-11-24, Unix seconds); bump with it.
const FIREFOX_RELEASED: u64 = 1_795_478_400;
/// A pin older than this warns. Mozilla ships every four weeks, so eight
/// weeks is two releases behind: the same window as Chromium's.
const UPDATE_WINDOW: Duration = Duration::from_secs(8 * 7 * 24 * 60 * 60);
const DOWNLOAD_IDLE: Duration = Duration::from_secs(30);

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

/// Writes the body of a URL to the file.
type Fetch<'a> = &'a dyn Fn(&str, &mut File) -> io::Result<()>;

/// Path of the pinned build's executable in `cache_dir`, downloading and
/// verifying it if missing. Blocking; concurrent callers on one cache
/// share the installation.
pub fn ensure_firefox(cache_dir: &Path) -> io::Result<PathBuf> {
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    if let Some(warning) = staleness_warning(now) {
        eprintln!("{warning}");
    }
    let platform = platform()?;
    let sha256 = PINNED
        .iter()
        .find(|(p, _)| *p == platform)
        .map(|(_, sha)| *sha)
        .expect("every platform() has a pinned hash");
    install(cache_dir, platform, sha256, &download)
}

fn install(cache_dir: &Path, platform: &str, sha256: &str, fetch: Fetch) -> io::Result<PathBuf> {
    let build = format!("firefox-{FIREFOX_VERSION}-{platform}");
    let install = cache_dir.join(&build);
    let exe = install.join("firefox").join("firefox");
    if exe.is_file() {
        return Ok(exe);
    }
    fs::create_dir_all(cache_dir)?;
    let lock = File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(cache_dir.join(format!("{build}.lock")))?;
    lock.lock()?;
    // Another process may have installed the build while we waited.
    if exe.is_file() {
        return Ok(exe);
    }

    let url = url(platform);
    let mut archive = tempfile::tempfile_in(cache_dir)?;
    let started = Instant::now();
    fetch(&url, &mut archive)?;
    eprintln!(
        "Firefox {FIREFOX_VERSION}: downloaded in {:.2?}",
        started.elapsed()
    );

    let started = Instant::now();
    archive.rewind()?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = archive.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hex(&hasher.finalize());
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
    if !staging.path().join("firefox/firefox").is_file() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("{} missing after unpacking", exe.display()),
        ));
    }
    match fs::rename(staging.path(), &install) {
        Ok(()) => {
            // The directory now lives at `install`; nothing left to clean.
            let _ = staging.keep();
        }
        // An older binary can install without taking the lock.
        Err(_) if exe.is_file() => {}
        Err(e) => return Err(e),
    }
    eprintln!(
        "Firefox {FIREFOX_VERSION}: verified and unpacked in {:.2?}",
        started.elapsed()
    );
    Ok(exe)
}

fn download(url: &str, out: &mut File) -> io::Result<()> {
    download_within(url, out, DOWNLOAD_IDLE, ureq::Proxy::try_from_env())
}

fn download_within(
    url: &str,
    out: &mut File,
    idle: Duration,
    proxy: Option<ureq::Proxy>,
) -> io::Result<()> {
    let failed =
        |e: &dyn std::fmt::Display| io::Error::other(format!("Firefox download {url}: {e}"));
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .proxy(proxy)
        .timeout_resolve(Some(idle))
        .timeout_connect(Some(idle))
        .timeout_per_read(Some(idle))
        .timeout_per_write(Some(idle))
        .build()
        .into();
    let response = agent.get(url).call().map_err(|e| failed(&e))?;
    io::copy(&mut response.into_body().into_reader(), out).map_err(|e| failed(&e))?;
    Ok(())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::{TcpListener, TcpStream};
    use std::thread;

    fn download_from(send: impl FnOnce(TcpStream) + Send + 'static) -> io::Result<Vec<u8>> {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(&stream);
            let mut line = String::new();
            loop {
                line.clear();
                assert_ne!(reader.read_line(&mut line).unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
            }
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nh")
                .unwrap();
            send(stream);
        });
        let mut archive = tempfile::tempfile().unwrap();
        let result = download_within(&url, &mut archive, Duration::from_secs(1), None);
        server.join().unwrap();
        result?;
        archive.rewind().unwrap();
        let mut bytes = Vec::new();
        archive.read_to_end(&mut bytes).unwrap();
        Ok(bytes)
    }

    #[test]
    fn a_stalled_firefox_download_is_named_in_the_error() {
        let error = download_from(|mut stream| {
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let _ = stream.read(&mut [0]);
        })
        .unwrap_err()
        .to_string();
        assert!(error.contains("Firefox download"), "{error}");
        assert!(error.to_lowercase().contains("timeout"), "{error}");
    }

    #[test]
    fn a_firefox_download_can_keep_making_progress_past_the_idle_limit() {
        let bytes = download_from(|mut stream| {
            for byte in b"ello" {
                thread::sleep(Duration::from_millis(350));
                if stream.write_all(&[*byte]).is_err() {
                    break;
                }
            }
        })
        .unwrap();
        assert_eq!(bytes, b"hello");
    }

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

    fn serve(bytes: &[u8]) -> impl Fn(&str, &mut File) -> io::Result<()> {
        move |_, out| out.write_all(bytes)
    }

    #[test]
    fn a_build_whose_hash_differs_from_the_pinned_one_is_refused() {
        let cache = tempfile::tempdir().unwrap();
        let platform = platform().unwrap();
        let pinned = PINNED.iter().find(|(p, _)| *p == platform).unwrap().1;
        let err = install(cache.path(), platform, pinned, &serve(&fake_build())).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{err}");
        assert!(err.to_string().contains("expected"), "{err}");
        let left: Vec<_> = fs::read_dir(cache.path())
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(
            left,
            [cache
                .path()
                .join(format!("firefox-{FIREFOX_VERSION}-{platform}.lock"))]
        );
    }

    #[test]
    fn a_matching_build_is_unpacked_once_and_then_used_offline() {
        let cache = tempfile::tempdir().unwrap();
        let bytes = fake_build();
        let digest = hex(&Sha256::digest(&bytes));
        let platform = platform().unwrap();
        let exe = install(cache.path(), platform, &digest, &serve(&bytes)).unwrap();
        assert!(exe.ends_with("firefox/firefox"), "{}", exe.display());
        assert_eq!(fs::read(&exe).unwrap(), b"#!/bin/sh\n");
        let offline = |url: &str, _: &mut File| -> io::Result<()> {
            Err(io::Error::other(format!("{url}: network is unreachable")))
        };
        assert_eq!(
            install(cache.path(), platform, &digest, &offline).unwrap(),
            exe
        );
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
