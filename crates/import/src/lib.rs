//! Reads cookies and saved logins from a Chrome-family profile (Chrome,
//! Arc, Brave, Edge): its `Cookies` and `Login Data` SQLite files.
//!
//! Each file is copied into memory with SQLite's online backup API from a
//! read-only connection, so a committed row still in the write-ahead log is
//! read and the source is never written. `v10` values are decrypted with
//! AES-128-CBC under a key derived from the browser's Safe Storage password
//! (PBKDF2-SHA1, salt `saltysalt`, 1003 iterations). The password comes from
//! a [`KeySource`]; on macOS the real one is the browser's Keychain entry.

use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aes::cipher::{BlockModeDecrypt, KeyIvInit, block_padding::Pkcs7};
use rusqlite::{Connection, OpenFlags, backup};
use sha2::{Digest, Sha256};

mod discovery;
pub use discovery::{BrowserProfiles, Profile, discover};

/// A Chrome-family browser.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Browser {
    Chrome,
    Arc,
    Brave,
    Edge,
}

impl Browser {
    /// The Keychain service that holds its Safe Storage password on macOS.
    pub fn safe_storage_service(self) -> &'static str {
        match self {
            Browser::Chrome => "Chrome Safe Storage",
            Browser::Arc => "Arc Safe Storage",
            Browser::Brave => "Brave Safe Storage",
            Browser::Edge => "Microsoft Edge Safe Storage",
        }
    }
}

/// Where a browser's Safe Storage password comes from.
pub trait KeySource {
    fn password(&self, browser: Browser) -> Result<Vec<u8>, String>;
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{browser:?} Safe Storage password: {reason}")]
    Key { browser: Browser, reason: String },
    #[error("{file}: {source}")]
    Sqlite {
        file: String,
        source: rusqlite::Error,
    },
    #[error("{file}: the database stayed locked; quit the browser and try again")]
    Locked { file: String },
}

/// What a read gave: the items, and each one it left out with the reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Read<T> {
    pub items: Vec<T>,
    pub skipped: Vec<Skipped>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skipped {
    /// The cookie's name and domain, or the login's origin and username.
    pub item: String,
    pub reason: SkipReason,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkipReason {
    /// The cookie has a partition key, which the target store cannot keep.
    Partitioned,
    /// The value is encrypted in a format other than `v10`.
    UnsupportedEncryption,
    /// The value did not decrypt with the key: a wrong password or a corrupt row.
    Undecryptable,
    /// The person chose never to save a password for the site.
    NeverSaved,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SameSite {
    Unspecified,
    None,
    Lax,
    Strict,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cookie {
    pub name: String,
    pub value: String,
    /// The domain without a leading dot.
    pub domain: String,
    /// Sent only to `domain` itself, not its subdomains.
    pub host_only: bool,
    pub path: String,
    /// `None`: a session cookie, which ends with the browser session.
    pub expires: Option<SystemTime>,
    pub secure: bool,
    pub http_only: bool,
    pub same_site: SameSite,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Login {
    pub origin: String,
    pub action: String,
    pub signon_realm: String,
    pub username: String,
    pub password: String,
    pub created: Option<SystemTime>,
    /// `None` when the source never recorded it.
    pub password_modified: Option<SystemTime>,
}

/// The AES key a Safe Storage password gives.
struct Key([u8; 16]);

impl Key {
    fn derive(password: &[u8]) -> Key {
        let mut key = [0; 16];
        pbkdf2::pbkdf2_hmac::<sha1::Sha1>(password, b"saltysalt", 1003, &mut key);
        Key(key)
    }

    fn fetch(browser: Browser, keys: &dyn KeySource) -> Result<Key, Error> {
        let password = keys
            .password(browser)
            .map_err(|reason| Error::Key { browser, reason })?;
        Ok(Key::derive(&password))
    }

    /// `None` when `blob` is `v10` data that does not decrypt; `Err` when it
    /// is in another format.
    fn decrypt(&self, blob: &[u8]) -> Result<Option<Vec<u8>>, SkipReason> {
        let Some(data) = blob.strip_prefix(b"v10") else {
            return Err(SkipReason::UnsupportedEncryption);
        };
        let iv = [b' '; 16];
        Ok(
            cbc::Decryptor::<aes::Aes128>::new(&self.0.into(), &iv.into())
                .decrypt_padded_vec::<Pkcs7>(data)
                .ok(),
        )
    }
}

/// The cookies in `profile`'s `Cookies` file. With `site`, a registrable
/// domain such as `example.com`, only that domain's and its subdomains'
/// cookies.
pub fn cookies(
    browser: Browser,
    profile: &Path,
    keys: &dyn KeySource,
    site: Option<&str>,
) -> Result<Read<Cookie>, Error> {
    const FILE: &str = "Cookies";
    let db = snapshot(&discovery::cookie_file(profile))?;
    let key = Key::fetch(browser, keys)?;
    let sqlite = |source| Error::Sqlite {
        file: FILE.into(),
        source,
    };
    // Version 24 and later prepend SHA-256 of the host to each plaintext.
    let host_digest = meta_version(&db).map_err(sqlite)? >= 24;
    let partition = if has_column(&db, "cookies", "top_frame_site_key").map_err(sqlite)? {
        "top_frame_site_key"
    } else {
        "''"
    };
    let mut statement = db
        .prepare(&format!(
            "SELECT host_key, name, value, encrypted_value, path, expires_utc, is_secure, \
             is_httponly, samesite, is_persistent, {partition} FROM cookies ORDER BY rowid"
        ))
        .map_err(sqlite)?;
    let mut rows = statement.query([]).map_err(sqlite)?;
    let mut read = Read {
        items: Vec::new(),
        skipped: Vec::new(),
    };
    while let Some(row) = rows.next().map_err(sqlite)? {
        let host: String = row.get(0).map_err(sqlite)?;
        let name: String = row.get(1).map_err(sqlite)?;
        let domain = host.strip_prefix('.').unwrap_or(&host);
        if site.is_some_and(|site| !in_site(domain, site)) {
            continue;
        }
        let mut skip = |reason| {
            read.skipped.push(Skipped {
                item: format!("cookie {name} for {host}"),
                reason,
            });
        };
        let partition_key: String = row.get(10).map_err(sqlite)?;
        if !partition_key.is_empty() {
            skip(SkipReason::Partitioned);
            continue;
        }
        let plain: String = row.get(2).map_err(sqlite)?;
        let encrypted: Vec<u8> = row.get(3).map_err(sqlite)?;
        let value = if encrypted.is_empty() {
            plain
        } else {
            let digest = host_digest.then(|| Sha256::digest(host.as_bytes()));
            match key.decrypt(&encrypted) {
                Err(reason) => {
                    skip(reason);
                    continue;
                }
                Ok(bytes) => {
                    let text = bytes.and_then(|bytes| match digest {
                        Some(digest) => bytes.strip_prefix(digest.as_slice()).map(<[u8]>::to_vec),
                        None => Some(bytes),
                    });
                    match text.and_then(|text| String::from_utf8(text).ok()) {
                        Some(text) => text,
                        None => {
                            skip(SkipReason::Undecryptable);
                            continue;
                        }
                    }
                }
            }
        };
        let persistent: bool = row.get(9).map_err(sqlite)?;
        let expires = if persistent {
            chrome_time(row.get(5).map_err(sqlite)?)
        } else {
            None
        };
        read.items.push(Cookie {
            name,
            value,
            domain: domain.to_owned(),
            host_only: !host.starts_with('.'),
            path: row.get(4).map_err(sqlite)?,
            expires,
            secure: row.get(6).map_err(sqlite)?,
            http_only: row.get(7).map_err(sqlite)?,
            same_site: match row.get::<_, i64>(8).map_err(sqlite)? {
                0 => SameSite::None,
                1 => SameSite::Lax,
                2 => SameSite::Strict,
                _ => SameSite::Unspecified,
            },
        });
    }
    Ok(read)
}

/// The saved logins in `profile`'s `Login Data` file. With `site`, only the
/// logins whose sign-on realm is on that registrable domain.
pub fn logins(
    browser: Browser,
    profile: &Path,
    keys: &dyn KeySource,
    site: Option<&str>,
) -> Result<Read<Login>, Error> {
    const FILE: &str = "Login Data";
    let db = snapshot(&profile.join(FILE))?;
    let key = Key::fetch(browser, keys)?;
    let sqlite = |source| Error::Sqlite {
        file: FILE.into(),
        source,
    };
    let mut statement = db
        .prepare(
            "SELECT origin_url, action_url, signon_realm, username_value, password_value, \
             date_created, date_password_modified, blacklisted_by_user FROM logins",
        )
        .map_err(sqlite)?;
    let mut rows = statement.query([]).map_err(sqlite)?;
    let mut read = Read {
        items: Vec::new(),
        skipped: Vec::new(),
    };
    while let Some(row) = rows.next().map_err(sqlite)? {
        let origin: String = row.get(0).map_err(sqlite)?;
        let signon_realm: String = row.get(2).map_err(sqlite)?;
        if site.is_some_and(|site| !url_host(&signon_realm).is_some_and(|h| in_site(h, site))) {
            continue;
        }
        let username: String = row.get(3).map_err(sqlite)?;
        let mut skip = |reason| {
            read.skipped.push(Skipped {
                item: format!("login {username} for {origin}"),
                reason,
            });
        };
        if row.get::<_, bool>(7).map_err(sqlite)? {
            skip(SkipReason::NeverSaved);
            continue;
        }
        let encrypted: Vec<u8> = row.get(4).map_err(sqlite)?;
        let password = match key.decrypt(&encrypted) {
            Err(reason) => {
                skip(reason);
                continue;
            }
            Ok(bytes) => match bytes.and_then(|bytes| String::from_utf8(bytes).ok()) {
                Some(password) => password,
                None => {
                    skip(SkipReason::Undecryptable);
                    continue;
                }
            },
        };
        read.items.push(Login {
            origin,
            action: row.get(1).map_err(sqlite)?,
            signon_realm,
            username,
            password,
            created: chrome_time(row.get(5).map_err(sqlite)?),
            password_modified: chrome_time(row.get(6).map_err(sqlite)?),
        });
    }
    Ok(read)
}

/// An in-memory copy of the database at `path`, taken from a read-only
/// connection.
fn snapshot(path: &Path) -> Result<Connection, Error> {
    let file = path
        .file_name()
        .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
    let sqlite = |source| Error::Sqlite {
        file: file.clone(),
        source,
    };
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    // A read-only connection to a WAL-mode file whose log is gone still
    // creates `-wal` and `-shm`. With no log no writer has it open, so the
    // main file holds every row and can be read as immutable.
    let source = if is_wal_mode(path) && !sidecar(path, "-wal").exists() {
        Connection::open_with_flags(
            format!("file:{}?immutable=1", uri_path(path)),
            flags | OpenFlags::SQLITE_OPEN_URI,
        )
    } else {
        Connection::open_with_flags(path, flags)
    }
    .map_err(sqlite)?;
    // The loop below retries itself; SQLite's own wait would stretch each try.
    source.busy_timeout(Duration::ZERO).map_err(sqlite)?;
    let mut copy = Connection::open_in_memory().map_err(sqlite)?;
    {
        let backup = backup::Backup::new(&source, &mut copy).map_err(sqlite)?;
        // A browser that is running may hold a write lock for a moment.
        let mut tries = 0;
        loop {
            match backup.step(-1).map_err(sqlite)? {
                backup::StepResult::Done => break,
                backup::StepResult::More => {}
                backup::StepResult::Busy | backup::StepResult::Locked if tries < 50 => {
                    tries += 1;
                    std::thread::sleep(Duration::from_millis(20));
                }
                _ => {
                    return Err(Error::Locked { file });
                }
            }
        }
    }
    Ok(copy)
}

/// The header's read and write versions are 2 for a WAL-mode database.
fn is_wal_mode(path: &Path) -> bool {
    use std::io::Read;
    let mut header = [0; 20];
    std::fs::File::open(path)
        .and_then(|mut f| f.read_exact(&mut header))
        .is_ok_and(|()| header[18] == 2 && header[19] == 2)
}

fn sidecar(path: &Path, suffix: &str) -> std::path::PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

/// `path` for a SQLite URI: `%`, `?` and `#` escaped.
fn uri_path(path: &Path) -> String {
    let mut out = String::new();
    for c in path.to_string_lossy().chars() {
        match c {
            '%' => out.push_str("%25"),
            '?' => out.push_str("%3f"),
            '#' => out.push_str("%23"),
            c => out.push(c),
        }
    }
    out
}

/// The `meta` table's `version`; 0 when it has none.
fn meta_version(db: &Connection) -> rusqlite::Result<i64> {
    let version: Option<String> = db
        .query_row("SELECT value FROM meta WHERE key = 'version'", [], |row| {
            row.get(0)
        })
        .or_else(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            e => Err(e),
        })?;
    Ok(version.and_then(|v| v.parse().ok()).unwrap_or(0))
}

fn has_column(db: &Connection, table: &str, column: &str) -> rusqlite::Result<bool> {
    let mut statement = db.prepare(&format!("PRAGMA table_info({table})"))?;
    let names = statement.query_map([], |row| row.get::<_, String>(1))?;
    for name in names {
        if name? == column {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Microseconds since 1601-01-01 UTC; 0 means none.
fn chrome_time(micros: i64) -> Option<SystemTime> {
    const UNIX_FROM_1601_SECS: i64 = 11_644_473_600;
    if micros <= 0 {
        return None;
    }
    let unix_micros = micros - UNIX_FROM_1601_SECS * 1_000_000;
    let offset = Duration::from_micros(unix_micros.unsigned_abs());
    if unix_micros >= 0 {
        UNIX_EPOCH.checked_add(offset)
    } else {
        UNIX_EPOCH.checked_sub(offset)
    }
}

/// `domain` is `site` or one of its subdomains in the same registrable
/// domain. Loopback names and IP addresses are matched by host only.
fn in_site(domain: &str, site: &str) -> bool {
    // Chrome keeps a trailing dot in the host, so `example.com.` and
    // `example.com` are different hosts.
    if domain.ends_with('.') != site.ends_with('.') {
        return false;
    }
    let domain = domain.trim_end_matches('.').to_ascii_lowercase();
    let site = site.trim_end_matches('.').to_ascii_lowercase();
    if domain == site {
        return true;
    }
    if site == "localhost"
        || site
            .trim_matches(['[', ']'])
            .parse::<std::net::IpAddr>()
            .is_ok()
    {
        return false;
    }
    // Under a nested public suffix a subdomain is its own site:
    // `bucket.s3.amazonaws.com` does not belong to `amazonaws.com`.
    domain.ends_with(&format!(".{site}")) && psl::domain_str(&domain) == Some(site.as_str())
}

/// `https://a.example.com:8443/` → `a.example.com`.
fn url_host(url: &str) -> Option<&str> {
    let rest = url.split_once("://")?.1;
    let authority = rest.split(['/', '?', '#']).next()?;
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    Some(host.split(':').next().unwrap_or(host)).filter(|host| !host.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_site_takes_its_subdomains_and_nothing_else() {
        assert!(in_site("example.com", "example.com"));
        assert!(in_site("a.b.Example.com", "example.com"));
        assert!(!in_site("badexample.com", "example.com"));
        assert!(!in_site("example.com.evil", "example.com"));
        assert!(!in_site("com", "example.com"));
        assert!(in_site("www.amazonaws.com", "amazonaws.com"));
        assert!(!in_site("sample.s3.amazonaws.com", "amazonaws.com"));
        assert!(in_site("login.example.com.", "example.com."));
        assert!(!in_site("login.example.com", "example.com."));
        assert!(!in_site("login.example.com.", "example.com"));
        for host in ["localhost", "127.0.0.1", "[::1]"] {
            assert!(in_site(host, host));
            assert!(!in_site(&format!("child.{host}"), host));
        }
    }

    #[test]
    fn a_url_gives_its_host() {
        assert_eq!(
            url_host("https://a.example.com:8443/x"),
            Some("a.example.com")
        );
        assert_eq!(url_host("https://u@example.com/"), Some("example.com"));
        assert_eq!(url_host("android://hash@com.app/"), Some("com.app"));
        assert_eq!(url_host("example.com"), None);
    }

    #[test]
    fn chrome_times_count_from_1601() {
        assert_eq!(chrome_time(0), None);
        assert_eq!(chrome_time(11_644_473_600_000_000), Some(UNIX_EPOCH));
        let later = 11_644_473_600_000_000 + 2_000_000_000_000_000;
        assert_eq!(
            chrome_time(later),
            Some(UNIX_EPOCH + Duration::from_secs(2_000_000_000))
        );
    }
}
