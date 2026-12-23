//! The importer over generated Chrome-family profiles, with a fake key
//! source and a known password.

use std::path::Path;
use std::time::{Duration, UNIX_EPOCH};

use aes::cipher::{BlockModeEncrypt, KeyIvInit, block_padding::Pkcs7};
use clast_browser_import::{Browser, Cookie, KeySource, SameSite, SkipReason, cookies, logins};
use rusqlite::{Connection, params};
use sha2::{Digest, Sha256};

const PASSWORD: &[u8] = b"fixture-safe-storage-password";

struct Fixed(&'static [u8]);

impl KeySource for Fixed {
    fn password(&self, browser: Browser) -> Result<Vec<u8>, String> {
        assert_eq!(browser, Browser::Brave);
        Ok(self.0.to_vec())
    }
}

/// `v10` data as Chrome writes it, under the key from `PASSWORD`.
fn v10(plain: &[u8]) -> Vec<u8> {
    let mut key = [0; 16];
    pbkdf2::pbkdf2_hmac::<sha1::Sha1>(PASSWORD, b"saltysalt", 1003, &mut key);
    let mut out = b"v10".to_vec();
    out.extend(
        cbc::Encryptor::<aes::Aes128>::new(&key.into(), &[b' '; 16].into())
            .encrypt_padded_vec::<Pkcs7>(plain),
    );
    out
}

/// Microseconds since 1601 for a Unix time.
fn chrome_time(unix_secs: i64) -> i64 {
    (unix_secs + 11_644_473_600) * 1_000_000
}

fn cookies_db(profile: &Path, version: i64) -> Connection {
    let db = Connection::open(profile.join("Cookies")).unwrap();
    db.execute_batch(&format!(
        "CREATE TABLE meta(key LONGVARCHAR NOT NULL UNIQUE PRIMARY KEY, value LONGVARCHAR);
         INSERT INTO meta VALUES ('version', '{version}');
         CREATE TABLE cookies(creation_utc INTEGER NOT NULL, host_key TEXT NOT NULL,
           top_frame_site_key TEXT NOT NULL, name TEXT NOT NULL, value TEXT NOT NULL,
           encrypted_value BLOB NOT NULL, path TEXT NOT NULL, expires_utc INTEGER NOT NULL,
           is_secure INTEGER NOT NULL, is_httponly INTEGER NOT NULL,
           last_access_utc INTEGER NOT NULL, has_expires INTEGER NOT NULL,
           is_persistent INTEGER NOT NULL, priority INTEGER NOT NULL,
           samesite INTEGER NOT NULL, source_scheme INTEGER NOT NULL);"
    ))
    .unwrap();
    db
}

#[allow(clippy::too_many_arguments)]
fn add_cookie(
    db: &Connection,
    host: &str,
    partition: &str,
    name: &str,
    value: &str,
    encrypted: &[u8],
    expires: Option<i64>,
    samesite: i64,
) {
    db.execute(
        "INSERT INTO cookies VALUES (0, ?1, ?2, ?3, ?4, ?5, '/', ?6, 1, 1, 0, ?7, ?7, 1, ?8, 2)",
        params![
            host,
            partition,
            name,
            value,
            encrypted,
            expires.map_or(0, chrome_time),
            expires.is_some(),
            samesite
        ],
    )
    .unwrap();
}

fn digest_prefixed(host: &str, value: &str) -> Vec<u8> {
    let mut plain = Sha256::digest(host.as_bytes()).to_vec();
    plain.extend_from_slice(value.as_bytes());
    plain
}

fn by_name<'a>(cookies: &'a [Cookie], name: &str) -> &'a Cookie {
    cookies.iter().find(|c| c.name == name).unwrap()
}

#[test]
fn v10_values_decrypt_with_the_host_digest_on_newer_databases() {
    let dir = tempfile::tempdir().unwrap();
    let db = cookies_db(dir.path(), 24);
    let later = 2_000_000_000;
    let enc = v10(&digest_prefixed(".example.com", "s3cret"));
    add_cookie(&db, ".example.com", "", "sid", "", &enc, Some(later), 1);
    let enc = v10(&digest_prefixed("app.example.com", "abc"));
    add_cookie(&db, "app.example.com", "", "host", "", &enc, None, 2);
    add_cookie(&db, "plain.test", "", "plain", "visible", b"", None, -1);
    drop(db);

    let read = cookies(Browser::Brave, dir.path(), &Fixed(PASSWORD), None).unwrap();
    assert!(read.skipped.is_empty(), "{:?}", read.skipped);
    let sid = by_name(&read.items, "sid");
    assert_eq!(
        (sid.value.as_str(), sid.domain.as_str(), sid.host_only),
        ("s3cret", "example.com", false)
    );
    assert_eq!(
        sid.expires,
        Some(UNIX_EPOCH + Duration::from_secs(later as u64))
    );
    assert_eq!(sid.same_site, SameSite::Lax);
    assert!(sid.secure && sid.http_only);

    // A host-only cookie stays host-only, a session cookie stays a session cookie.
    let host = by_name(&read.items, "host");
    assert_eq!((host.value.as_str(), host.host_only), ("abc", true));
    assert_eq!((host.expires, host.same_site), (None, SameSite::Strict));
    assert_eq!(by_name(&read.items, "plain").value, "visible");
}

#[test]
fn v10_values_decrypt_without_the_digest_on_older_databases() {
    let dir = tempfile::tempdir().unwrap();
    let db = cookies_db(dir.path(), 23);
    add_cookie(&db, ".example.com", "", "sid", "", &v10(b"s3cret"), None, 0);
    drop(db);
    let read = cookies(Browser::Brave, dir.path(), &Fixed(PASSWORD), None).unwrap();
    assert_eq!(read.items[0].value, "s3cret");
    assert_eq!(read.items[0].same_site, SameSite::None);
}

#[test]
fn a_committed_row_still_in_the_wal_is_read_and_the_source_is_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let db = cookies_db(dir.path(), 24);
    db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
        .unwrap();
    let enc = v10(&digest_prefixed(".example.com", "fresh"));
    add_cookie(&db, ".example.com", "", "wal", "", &enc, None, 1);
    // The writer stays open, as a running browser does, so the row is only in the WAL.
    let wal = dir.path().join("Cookies-wal");
    assert!(std::fs::metadata(&wal).unwrap().len() > 0);
    let main_before = std::fs::read(dir.path().join("Cookies")).unwrap();
    let wal_before = std::fs::read(&wal).unwrap();

    let read = cookies(Browser::Brave, dir.path(), &Fixed(PASSWORD), None).unwrap();
    assert_eq!(by_name(&read.items, "wal").value, "fresh");
    assert_eq!(
        std::fs::read(dir.path().join("Cookies")).unwrap(),
        main_before
    );
    assert_eq!(std::fs::read(&wal).unwrap(), wal_before);
    drop(db);
}

#[test]
fn an_exclusive_lock_is_reported_within_seconds() {
    let dir = tempfile::tempdir().unwrap();
    let db = cookies_db(dir.path(), 24);
    // A browser that keeps its database locked while it runs.
    db.execute_batch("PRAGMA locking_mode=EXCLUSIVE; BEGIN EXCLUSIVE; COMMIT;")
        .unwrap();
    let started = std::time::Instant::now();
    let e = cookies(Browser::Brave, dir.path(), &Fixed(PASSWORD), None).unwrap_err();
    assert!(
        matches!(e, clast_browser_import::Error::Locked { .. }),
        "{e}"
    );
    // 50 sleeps of 20 ms, which a hosted Mac stretches to over 5 s.
    let limit = if cfg!(target_os = "macos") { 15 } else { 3 };
    assert!(
        started.elapsed() < Duration::from_secs(limit),
        "{:?}",
        started.elapsed()
    );
    drop(db);
}

#[test]
fn a_closed_wal_database_in_an_odd_directory_name_reads() {
    let parent = tempfile::tempdir().unwrap();
    // Windows allows no question mark in a name.
    let name = if cfg!(windows) {
        "Profile 1 #2 %3"
    } else {
        "Profile ?1 #2 %3"
    };
    let dir = parent.path().join(name);
    std::fs::create_dir(&dir).unwrap();
    let db = cookies_db(&dir, 24);
    db.execute_batch("PRAGMA journal_mode=WAL;").unwrap();
    let enc = v10(&digest_prefixed(".example.com", "kept"));
    add_cookie(&db, ".example.com", "", "sid", "", &enc, None, 1);
    drop(db);
    let read = cookies(Browser::Brave, &dir, &Fixed(PASSWORD), None).unwrap();
    assert_eq!(by_name(&read.items, "sid").value, "kept");
    assert_eq!(file_names(&dir), ["Cookies"]);
}

fn file_names(dir: &Path) -> Vec<String> {
    let mut names: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[test]
fn a_closed_wal_database_gets_no_sidecar_files() {
    let dir = tempfile::tempdir().unwrap();
    let db = cookies_db(dir.path(), 24);
    db.execute_batch("PRAGMA journal_mode=WAL;").unwrap();
    let enc = v10(&digest_prefixed(".example.com", "kept"));
    add_cookie(&db, ".example.com", "", "sid", "", &enc, None, 1);
    // Closing checkpoints the WAL and removes the sidecars, as a browser that quit.
    drop(db);
    assert_eq!(file_names(dir.path()), ["Cookies"]);
    let before = std::fs::read(dir.path().join("Cookies")).unwrap();

    let read = cookies(Browser::Brave, dir.path(), &Fixed(PASSWORD), None).unwrap();
    assert_eq!(by_name(&read.items, "sid").value, "kept");
    assert_eq!(file_names(dir.path()), ["Cookies"]);
    assert_eq!(std::fs::read(dir.path().join("Cookies")).unwrap(), before);
}

#[test]
fn partitioned_and_undecryptable_cookies_are_skipped_and_counted() {
    let dir = tempfile::tempdir().unwrap();
    let db = cookies_db(dir.path(), 24);
    let enc = v10(&digest_prefixed(".example.com", "kept"));
    add_cookie(&db, ".example.com", "", "kept", "", &enc, None, 1);
    let enc = v10(&digest_prefixed(".embed.test", "p"));
    add_cookie(
        &db,
        ".embed.test",
        "https://top.test",
        "chips",
        "",
        &enc,
        None,
        0,
    );
    add_cookie(&db, ".example.com", "", "linux", "", b"v11garbage", None, 1);
    let mut wrong = v10(&digest_prefixed(".example.com", "x"));
    wrong[5] ^= 0xff;
    add_cookie(&db, ".example.com", "", "corrupt", "", &wrong, None, 1);
    drop(db);

    let read = cookies(Browser::Brave, dir.path(), &Fixed(PASSWORD), None).unwrap();
    let names: Vec<_> = read.items.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["kept"]);
    let skipped: Vec<_> = read
        .skipped
        .iter()
        .map(|s| (s.item.as_str(), s.reason.clone()))
        .collect();
    assert_eq!(
        skipped,
        [
            ("cookie chips for .embed.test", SkipReason::Partitioned),
            (
                "cookie linux for .example.com",
                SkipReason::UnsupportedEncryption
            ),
            ("cookie corrupt for .example.com", SkipReason::Undecryptable),
        ]
    );
}

#[test]
fn the_site_filter_returns_only_that_domain() {
    let dir = tempfile::tempdir().unwrap();
    let db = cookies_db(dir.path(), 24);
    for host in [
        ".example.com",
        "app.example.com",
        ".badexample.com",
        "other.test",
    ] {
        let enc = v10(&digest_prefixed(host, "v"));
        add_cookie(&db, host, "", host, "", &enc, None, 1);
    }
    let enc = v10(&digest_prefixed(".other.test", "p"));
    add_cookie(
        &db,
        ".other.test",
        "https://top.test",
        "chips",
        "",
        &enc,
        None,
        0,
    );
    drop(db);

    let read = cookies(
        Browser::Brave,
        dir.path(),
        &Fixed(PASSWORD),
        Some("example.com"),
    )
    .unwrap();
    let domains: Vec<_> = read.items.iter().map(|c| c.domain.as_str()).collect();
    assert_eq!(domains, ["example.com", "app.example.com"]);
    assert!(
        read.skipped.is_empty(),
        "another site's skips are not reported"
    );
}

#[test]
fn a_wrong_password_skips_every_encrypted_value() {
    let dir = tempfile::tempdir().unwrap();
    let db = cookies_db(dir.path(), 24);
    let enc = v10(&digest_prefixed(".example.com", "s"));
    add_cookie(&db, ".example.com", "", "sid", "", &enc, None, 1);
    drop(db);
    let read = cookies(Browser::Brave, dir.path(), &Fixed(b"wrong"), None).unwrap();
    assert!(read.items.is_empty());
    assert_eq!(read.skipped[0].reason, SkipReason::Undecryptable);
}

#[test]
fn a_refused_key_or_a_missing_file_is_an_error() {
    struct Refused;
    impl KeySource for Refused {
        fn password(&self, _: Browser) -> Result<Vec<u8>, String> {
            Err("the person denied access".into())
        }
    }
    let dir = tempfile::tempdir().unwrap();
    drop(cookies_db(dir.path(), 24));
    let e = cookies(Browser::Brave, dir.path(), &Refused, None).unwrap_err();
    assert_eq!(
        e.to_string(),
        "Brave Safe Storage password: the person denied access"
    );
    let empty = tempfile::tempdir().unwrap();
    let e = logins(Browser::Brave, empty.path(), &Fixed(PASSWORD), None).unwrap_err();
    assert!(e.to_string().starts_with("Login Data: "), "{e}");
    assert!(
        !empty.path().join("Login Data").exists(),
        "a missing file is not created"
    );
}

#[test]
fn logins_decrypt_and_keep_their_dates() {
    let dir = tempfile::tempdir().unwrap();
    let db = Connection::open(dir.path().join("Login Data")).unwrap();
    db.execute_batch(
        "CREATE TABLE logins(origin_url VARCHAR NOT NULL, action_url VARCHAR,
           username_element VARCHAR, username_value VARCHAR, password_element VARCHAR,
           password_value BLOB, signon_realm VARCHAR NOT NULL, date_created INTEGER NOT NULL,
           blacklisted_by_user INTEGER NOT NULL, date_password_modified INTEGER NOT NULL DEFAULT 0);",
    )
    .unwrap();
    let add = |origin: &str, user: &str, password: &[u8], modified: i64, never: bool| {
        db.execute(
            "INSERT INTO logins VALUES (?1, ?1, 'u', ?2, 'p', ?3, ?4, ?5, ?6, ?7)",
            params![
                origin,
                user,
                password,
                format!("{origin}/"),
                chrome_time(1_700_000_000),
                never,
                modified
            ],
        )
        .unwrap();
    };
    add(
        "https://example.com",
        "ada",
        &v10(b"pa55"),
        chrome_time(1_800_000_000),
        false,
    );
    add("https://app.example.com", "bob", &v10(b"pw"), 0, false);
    add("https://other.test", "", b"", 0, true);
    drop(db);

    let read = logins(Browser::Brave, dir.path(), &Fixed(PASSWORD), None).unwrap();
    let ada = &read.items[0];
    assert_eq!(
        (ada.username.as_str(), ada.password.as_str()),
        ("ada", "pa55")
    );
    assert_eq!(
        ada.password_modified,
        Some(UNIX_EPOCH + Duration::from_secs(1_800_000_000))
    );
    assert_eq!(read.items[1].password_modified, None);
    assert_eq!(read.skipped.len(), 1);
    assert_eq!(read.skipped[0].reason, SkipReason::NeverSaved);

    let site = logins(
        Browser::Brave,
        dir.path(),
        &Fixed(PASSWORD),
        Some("example.com"),
    )
    .unwrap();
    let users: Vec<_> = site.items.iter().map(|l| l.username.as_str()).collect();
    assert_eq!(users, ["ada", "bob"]);
    assert!(site.skipped.is_empty());
}
