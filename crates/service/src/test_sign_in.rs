//! Saved test sign-ins (#619): what [`Op::SaveTestSignIn`] keeps for another
//! private test workspace.
//!
//! Each is one file, `<state>/test-sign-ins/<id>.json`, mode 0600 in a 0700
//! directory. It is a credential: whoever has the id can restore it, so
//! ids are random and no list shows them. The first line says how to read
//! the second, the state itself.
//!
//! [`Op::SaveTestSignIn`]: clast_browser_protocol::Op::SaveTestSignIn

use std::fs::{self, OpenOptions};
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use clast_browser_engine::{Cookie, SameSite, SignInState, StorageItems};
use clast_browser_os::files::{self, Private as _};
use clast_browser_protocol::{
    CookieSameSite, ErrorBody, ErrorCode, SecretValue, SiteCookie, TestSignIn,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use url::Url;

use crate::err;

const DIR: &str = "test-sign-ins";
const VERSION: u32 = 1;
/// How long one is kept.
pub(crate) const KEEP: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// A save writes its file in far less. One that is older was left behind.
const WRITTEN_WITHIN: Duration = Duration::from_secs(60);
const MAX_ORIGINS: usize = 16;
/// Room for a full localStorage of several origins.
const MAX_BYTES: u64 = 64 << 20;
/// Answers everything in a workspace whose restore broke off.
pub(crate) const HALF: &str = "restoring a test sign-in failed partway and this workspace may hold a part of it; end it and restore into a new one";

/// Answers a restore that meets another call.
pub(crate) const BUSY: &str =
    "another call runs in this workspace; restore in a new one, before it opens a tab";

/// What every [`Header`] has, also one of another version.
#[derive(Deserialize)]
struct Version {
    version: u32,
}

#[derive(Serialize, Deserialize)]
struct Header {
    version: u32,
    engine: String,
    /// Of the second line, in hex.
    sha256: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Saved {
    cookies: Vec<SiteCookie>,
    /// Every saved origin, also one without an item.
    local_storage: Vec<(String, StorageItems)>,
}

/// `origins` as a page's `location.origin` has them, each once.
pub(crate) fn origins(given: &[String]) -> Result<Vec<String>, ErrorBody> {
    let origin = |given: &String| {
        let url = Url::parse(given).ok()?;
        let bare = matches!(url.scheme(), "http" | "https")
            && url.username().is_empty()
            && url.password().is_none()
            && url.path() == "/"
            && url.query().is_none()
            && url.fragment().is_none();
        bare.then(|| url.origin().ascii_serialization())
    };
    let mut origins = Vec::new();
    for given in given {
        // Not quoted: a URL can hold a credential.
        let origin = origin(given).ok_or_else(|| {
            bad("an origin is http or https, a host and a port, such as http://127.0.0.1:3000")
        })?;
        if !origins.contains(&origin) {
            origins.push(origin);
        }
    }
    match origins.len() {
        1..=MAX_ORIGINS => Ok(origins),
        _ => Err(bad(&format!("name 1 to {MAX_ORIGINS} origins"))),
    }
}

/// Keeps `state`, which `engine` holds.
pub(crate) fn save(
    state_dir: &Path,
    engine: &str,
    state: SignInState,
) -> Result<TestSignIn, ErrorBody> {
    if is_empty(&state) {
        let e = "the workspace holds no cookies or localStorage for these origins; sign in first";
        return Err(err(ErrorCode::NothingToCopy, e));
    }
    let id = crate::random_hex()[..32].to_owned();
    let now = SystemTime::now();
    let summary = summary(&id, &state, now);
    let saved = Saved {
        cookies: state.cookies.into_iter().map(site_cookie).collect(),
        local_storage: state.local_storage,
    };
    write(&state_dir.join(DIR), &id, engine, &saved, now).map_err(|e| {
        err(
            ErrorCode::Engine,
            &format!("the sign-in was not saved: {e}"),
        )
    })?;
    Ok(summary)
}

fn write(dir: &Path, id: &str, engine: &str, saved: &Saved, now: SystemTime) -> io::Result<()> {
    let state = serde_json::to_string(saved)?;
    if state.len() as u64 > MAX_BYTES / 2 {
        return Err(io::Error::other(format!(
            "it is over {} MiB",
            MAX_BYTES >> 21
        )));
    }
    let header = serde_json::to_string(&Header {
        version: VERSION,
        engine: engine.to_owned(),
        sha256: sha256(&state),
    })?;
    files::create_private_dir(dir)?;
    if !files::is_private_dir(dir)? {
        return Err(io::Error::other(format!(
            "{} is not private to this user",
            dir.display()
        )));
    }
    let (path, temp) = (file(dir, id), dir.join(format!(".{id}.tmp")));
    let written = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .private()
            .open_no_follow(&temp)?;
        files::check_private(&file)?;
        file.write_all(format!("{header}\n{state}\n").as_bytes())?;
        // What [`load`] counts from. Windows would set it only at the close.
        file.set_modified(now)?;
        fs::rename(&temp, &path)
    })();
    if written.is_err() {
        let _ = fs::remove_file(&temp);
    }
    written
}

/// The saved sign-in `id` for `engine`, without the cookies that expired
/// since.
pub(crate) fn load(
    state_dir: &Path,
    engine: &str,
    id: &str,
) -> Result<(SignInState, TestSignIn), ErrorBody> {
    let dir = own_dir(state_dir, id)?;
    let mut text = String::new();
    let mut read = || {
        let path = file(&dir, id);
        // Opening a pipe would wait for its other end.
        if !fs::symlink_metadata(&path)?.is_file() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let file = OpenOptions::new().read(true).open_no_follow(&path)?;
        files::check_unshared(&file)?;
        let saved_at = file.metadata()?.modified()?;
        file.take(MAX_BYTES).read_to_string(&mut text)?;
        Ok(saved_at)
    };
    let saved_at = read().map_err(|e: io::Error| match e.kind() {
        io::ErrorKind::NotFound => unknown(),
        io::ErrorKind::InvalidData => damaged(),
        _ => err(ErrorCode::Engine, &format!("it cannot be read: {e}")),
    })?;
    // Whether or not the file could be deleted.
    if is_older(saved_at, KEEP) {
        return Err(unknown());
    }
    let (header, state) = text.trim_end().split_once('\n').ok_or_else(damaged)?;
    let Version { version } = serde_json::from_str(header).map_err(|_| damaged())?;
    if version != VERSION {
        return Err(bad(
            "another version of the service saved this sign-in; sign in and save it again",
        ));
    }
    let header: Header = serde_json::from_str(header).map_err(|_| damaged())?;
    if header.engine != engine {
        return Err(bad(
            "another browser engine saved this sign-in; sign in and save it again",
        ));
    }
    if header.sha256 != sha256(state) {
        return Err(damaged());
    }
    let saved: Saved = serde_json::from_str(state).map_err(|_| damaged())?;
    let now = seconds(SystemTime::now());
    let state = SignInState {
        cookies: (saved.cookies.into_iter())
            .map(crate::engine_cookie)
            .filter(|c| c.expires.is_none_or(|at| at > now))
            .collect(),
        local_storage: saved.local_storage,
    };
    if is_empty(&state) {
        return Err(bad(
            "every cookie of this sign-in has expired; sign in and save it again",
        ));
    }
    let summary = summary(id, &state, saved_at);
    Ok((state, summary))
}

pub(crate) fn delete(state_dir: &Path, id: &str) -> Result<(), ErrorBody> {
    let dir = own_dir(state_dir, id)?;
    fs::remove_file(file(&dir, id)).map_err(|e| match e.kind() {
        io::ErrorKind::NotFound => unknown(),
        _ => err(ErrorCode::Engine, &format!("it was not deleted: {e}")),
    })
}

/// Removes what is past [`KEEP`], and what a save that died left.
pub(crate) fn sweep(state_dir: &Path) {
    let dir = state_dir.join(DIR);
    if !files::is_own_dir(&dir).unwrap_or(false) {
        return;
    }
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let name = name.to_str().unwrap_or_default();
        let (id, keep) = match name.strip_suffix(".json") {
            Some(id) => (Some(id), KEEP),
            None => (
                name.strip_prefix('.').and_then(|n| n.strip_suffix(".tmp")),
                WRITTEN_WITHIN,
            ),
        };
        let saved_at = entry.metadata().and_then(|m| m.modified());
        if id.is_some_and(is_id) && saved_at.is_ok_and(|at| is_older(at, keep)) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

fn is_older(saved_at: SystemTime, than: Duration) -> bool {
    saved_at.elapsed().is_ok_and(|age| age > than)
}

fn is_empty(state: &SignInState) -> bool {
    state.cookies.is_empty()
        && state
            .local_storage
            .iter()
            .all(|(_, items)| items.is_empty())
}

fn summary(id: &str, state: &SignInState, saved_at: SystemTime) -> TestSignIn {
    TestSignIn {
        id: SecretValue(id.to_owned()),
        origins: (state.local_storage.iter())
            .map(|(origin, _)| origin.clone())
            .collect(),
        cookies: state.cookies.len() as u64,
        local_storage: (state.local_storage.iter())
            .map(|(_, items)| items.len() as u64)
            .sum(),
        expires_at: seconds(saved_at + KEEP),
    }
}

/// The directory `id` may be in. Anything but an id names no file.
fn own_dir(state_dir: &Path, id: &str) -> Result<PathBuf, ErrorBody> {
    let dir = state_dir.join(DIR);
    if !is_id(id) {
        return Err(unknown());
    }
    match files::is_private_dir(&dir) {
        Ok(true) => Ok(dir),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Err(unknown()),
        _ => {
            let e = format!("the service's {DIR} directory is not private to its user");
            Err(err(ErrorCode::Engine, &e))
        }
    }
}

fn is_id(text: &str) -> bool {
    let hex = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
    text.len() == 32 && text.bytes().all(hex)
}

fn file(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.json"))
}

fn sha256(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

fn seconds(at: SystemTime) -> i64 {
    at.duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

fn site_cookie(c: Cookie) -> SiteCookie {
    SiteCookie {
        name: c.name,
        value: c.value,
        domain: c.domain,
        path: c.path,
        expires: c.expires,
        secure: c.secure,
        http_only: c.http_only,
        same_site: c.same_site.map(|s| match s {
            SameSite::Strict => CookieSameSite::Strict,
            SameSite::Lax => CookieSameSite::Lax,
            SameSite::None => CookieSameSite::None,
        }),
    }
}

fn bad(message: &str) -> ErrorBody {
    err(ErrorCode::BadRequest, message)
}

fn unknown() -> ErrorBody {
    let e = "no saved test sign-in has this id: it expired, was deleted or never existed";
    err(ErrorCode::UnknownSignin, e)
}

fn damaged() -> ErrorBody {
    bad("the saved sign-in is damaged; delete it, then sign in and save again")
}

#[cfg(test)]
mod tests {
    use super::*;

    const ORIGIN: &str = "http://127.0.0.1:3000";

    fn state(expires: Option<i64>) -> SignInState {
        SignInState {
            cookies: vec![Cookie {
                name: "sid".into(),
                value: "fixture-key-4711".into(),
                domain: "127.0.0.1".into(),
                path: "/".into(),
                expires,
                secure: false,
                http_only: true,
                same_site: Some(SameSite::Lax),
            }],
            local_storage: vec![(ORIGIN.into(), vec![("k".into(), "line\nbreak".into())])],
        }
    }

    fn saved(dir: &Path, state: SignInState) -> TestSignIn {
        save(dir, "chromium", state).unwrap()
    }

    #[test]
    fn origins_are_canonical_and_hold_nothing_else() {
        let read = |given: &str| origins(&[given.to_owned()]);
        assert_eq!(read("HTTP://LocalHost:80/").unwrap(), ["http://localhost"]);
        assert_eq!(
            read("https://a.test:8443").unwrap(),
            ["https://a.test:8443"]
        );
        let twice = [ORIGIN.to_owned(), format!("{ORIGIN}/")];
        assert_eq!(origins(&twice).unwrap(), [ORIGIN]);
        for bad in [
            "a.test",
            "file:///x",
            "about:blank",
            "http://a.test/login",
            "http://u:fixture-key@a.test",
            "http://a.test/?t=fixture-key",
        ] {
            let e = read(bad).unwrap_err();
            assert_eq!(e.code, ErrorCode::BadRequest, "{bad}");
            assert!(!e.message.contains("fixture-key"), "{}", e.message);
        }
        assert!(origins(&[]).is_err());
        let many: Vec<_> = (0..=MAX_ORIGINS)
            .map(|n| format!("http://a{n}.test"))
            .collect();
        assert!(origins(&many).is_err());
    }

    #[test]
    fn a_saved_sign_in_is_private_reads_back_and_can_be_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let kept = saved(dir.path(), state(None));
        assert_eq!((kept.cookies, kept.local_storage), (1, 1));
        let (read, summary) = load(dir.path(), "chromium", &kept.id.0).unwrap();
        assert!(read == state(None));
        assert_eq!(summary, kept);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = |path: &Path| path.metadata().unwrap().permissions().mode() & 0o777;
            let dir = dir.path().join(DIR);
            assert_eq!(mode(&dir), 0o700);
            assert_eq!(mode(&file(&dir, &kept.id.0)), 0o600);
        }
        delete(dir.path(), &kept.id.0).unwrap();
        for gone in [
            delete(dir.path(), &kept.id.0).unwrap_err(),
            load(dir.path(), "chromium", &kept.id.0)
                .map(drop)
                .unwrap_err(),
            load(dir.path(), "chromium", "../owner-token")
                .map(drop)
                .unwrap_err(),
        ] {
            assert_eq!(gone.code, ErrorCode::UnknownSignin);
        }
        let none = SignInState {
            local_storage: vec![(ORIGIN.into(), vec![])],
            ..SignInState::default()
        };
        let empty = save(dir.path(), "chromium", none);
        assert_eq!(empty.unwrap_err().code, ErrorCode::NothingToCopy);
    }

    #[test]
    fn a_changed_file_or_another_engine_or_version_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let id = saved(dir.path(), state(None)).id.0;
        let path = file(&dir.path().join(DIR), &id);
        let good = fs::read_to_string(&path).unwrap();
        let refusal = |text: &str| {
            fs::write(&path, text).unwrap();
            let e = load(dir.path(), "chromium", &id).map(drop).unwrap_err();
            assert_eq!(e.code, ErrorCode::BadRequest);
            assert!(!e.message.contains("4711"), "{}", e.message);
            e.message
        };
        for changed in [
            "",
            "{}",
            "[]\n{}",
            &good.replacen("\"cookies\"", "\"origins\":[],\"cookies\"", 1),
            &good[..good.len() / 2],
            &good.replace("4711", "4712"),
            &good.replacen("\"version\":1", "\"version\":", 1),
        ] {
            assert!(refusal(changed).contains("damaged"), "{changed}");
        }
        assert!(refusal(&good.replacen("\"version\":1", "\"version\":2", 1)).contains("version"));
        fs::write(&path, good).unwrap();
        let other = load(dir.path(), "firefox", &id).map(drop).unwrap_err();
        assert!(
            other.message.contains("another browser engine"),
            "{other:?}"
        );
        load(dir.path(), "chromium", &id).map(drop).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_file_or_directory_others_can_open_is_refused() {
        use std::os::unix::fs::PermissionsExt as _;
        let state_dir = tempfile::tempdir().unwrap();
        let id = saved(state_dir.path(), state(None)).id.0;
        let dir = state_dir.path().join(DIR);
        let file = file(&dir, &id);
        for (path, open, private) in [(&file, 0o644, 0o600), (&dir, 0o755, 0o700)] {
            let set = |mode| fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
            set(open);
            let refused = load(state_dir.path(), "chromium", &id).map(drop);
            assert_eq!(refused.unwrap_err().code, ErrorCode::Engine);
            set(private);
            load(state_dir.path(), "chromium", &id).map(drop).unwrap();
        }
        fs::remove_file(&file).unwrap();
        let made = std::process::Command::new("mkfifo").arg(&file).status();
        assert!(made.unwrap().success());
        let refused = load(state_dir.path(), "chromium", &id).map(drop);
        assert_eq!(refused.unwrap_err().code, ErrorCode::BadRequest);
    }

    #[test]
    fn expired_cookies_and_old_files_are_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let mut expired = state(Some(1));
        let id = saved(dir.path(), expired.clone()).id.0;
        let (read, summary) = load(dir.path(), "chromium", &id).unwrap();
        assert!(read.cookies.is_empty());
        assert_eq!((summary.cookies, summary.local_storage), (0, 1));
        expired.local_storage.clear();
        let none = saved(dir.path(), expired).id.0;
        let e = load(dir.path(), "chromium", &none).map(drop).unwrap_err();
        assert!(e.message.contains("expired"), "{e:?}");

        let path = file(&dir.path().join(DIR), &id);
        let old = SystemTime::now() - KEEP - Duration::from_secs(60);
        let opened = OpenOptions::new().write(true).open(&path).unwrap();
        opened.set_modified(old).unwrap();
        drop(opened);
        let e = load(dir.path(), "chromium", &id).map(drop).unwrap_err();
        assert_eq!(e.code, ErrorCode::UnknownSignin);
        assert!(path.exists(), "refused by its age, not by a cleanup");
        // Not a file it did not write, however old.
        let other = dir.path().join(DIR).join("notes.json");
        fs::write(&other, "").unwrap();
        let opened = OpenOptions::new().write(true).open(&other).unwrap();
        opened.set_modified(old).unwrap();
        // Left by a save that died, and one still written.
        let (left, written) = [('a', 120), ('b', 0)]
            .map(|(id, age)| {
                let temp = dir
                    .path()
                    .join(DIR)
                    .join(format!(".{}.tmp", id.to_string().repeat(32)));
                let made = fs::File::create(&temp).unwrap();
                let at = SystemTime::now() - Duration::from_secs(age);
                made.set_modified(at).unwrap();
                temp
            })
            .into();
        sweep(dir.path());
        assert!(!path.exists() && other.exists());
        assert!(!left.exists() && written.exists());
    }
}
