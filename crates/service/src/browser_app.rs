//! The registered browser app (#532): the app the person chose to show the
//! agents' visible windows and to host WebKit workspaces, in place of Clast
//! Browser. One file in the state directory names it; with none chosen it is
//! Clast Browser, found beside the service.
//!
//! An app is known by its socket. A workspace and its site data stay with the
//! app that hosted them, so the file keeps the program of every app that was
//! ever registered, in one place: an app that moved registers again and is
//! found by all it hosts.

use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use clast_browser_os::files::{self, Private as _};
use clast_browser_os::local;
use clast_browser_protocol::{BrowserApp, ErrorBody, ErrorCode};
use serde::{Deserialize, Serialize};

use crate::{Service, err, lock, webkit_host::Launcher};

const FILE: &str = "browser-app.json";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Kept {
    /// The socket of the app the person chose.
    chosen: Option<PathBuf>,
    apps: Vec<BrowserApp>,
}

impl Kept {
    fn on(&self, socket: &Path) -> Option<&BrowserApp> {
        self.apps.iter().find(|a| a.socket == socket)
    }
}

pub(crate) struct Registered {
    path: PathBuf,
    kept: Mutex<Kept>,
}

impl Registered {
    pub(crate) fn load(state_dir: &Path) -> Self {
        let path = state_dir.join(FILE);
        let kept = match read(&path) {
            Ok(kept) => kept,
            Err(e) if e.kind() == io::ErrorKind::NotFound => Kept::default(),
            Err(e) => {
                let path = path.display();
                eprintln!("clast-browserd: {path}: {e}; Clast Browser is the browser app");
                Kept::default()
            }
        };
        Self {
            path,
            kept: Mutex::new(kept),
        }
    }

    /// The app the person chose; `None` for Clast Browser.
    pub(crate) fn get(&self) -> Option<BrowserApp> {
        let kept = lock(&self.kept);
        kept.on(kept.chosen.as_deref()?).cloned()
    }

    /// The socket of [`Self::get`].
    pub(crate) fn socket(&self) -> Option<PathBuf> {
        self.get().map(|app| app.socket)
    }

    /// The app on `socket`, chosen or not, as it was last registered.
    fn on(&self, socket: &Path) -> Option<BrowserApp> {
        lock(&self.kept).on(socket).cloned()
    }

    /// Chooses `app` on the disk, then for this service.
    fn set(&self, app: Option<BrowserApp>) -> io::Result<()> {
        let mut kept = lock(&self.kept);
        let mut next = kept.clone();
        next.chosen = app.as_ref().map(|app| app.socket.clone());
        if let Some(app) = app {
            next.apps.retain(|a| a.socket != app.socket);
            next.apps.push(app);
        }
        self.write(&next)?;
        *kept = next;
        Ok(())
    }

    fn write(&self, kept: &Kept) -> io::Result<()> {
        if let Some(dir) = self.path.parent() {
            files::create_private_dir(dir)?;
        }
        let temporary = self.path.with_extension("json.tmp");
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .private()
            .open(&temporary)?;
        file.write_all(&serde_json::to_vec(kept)?)?;
        file.sync_all()?;
        std::fs::rename(&temporary, &self.path)
    }
}

/// Reads the file, which must be this user's alone: it names programs to
/// start.
fn read(path: &Path) -> io::Result<Kept> {
    let mut file = std::fs::File::open(path)?;
    files::check_unshared(&file)?;
    let mut text = Vec::new();
    file.read_to_end(&mut text)?;
    Ok(serde_json::from_slice(&text)?)
}

impl Service {
    /// Lets registered apps be started for the service on `socket` where
    /// there is no Mac app ([`Service::set_webkit_host`]).
    pub fn set_app_socket(&self, socket: PathBuf, state_dir: Option<PathBuf>) {
        *lock(&self.other_apps) = Some(Launcher::new(PathBuf::new(), socket, state_dir));
    }

    /// How to reach the registered app on `socket`, or the Mac app for `None`.
    pub(crate) fn launcher(&self, socket: Option<&Path>) -> Option<Launcher> {
        let mac = lock(&self.webkit).clone();
        let Some(socket) = socket else { return mac };
        let app = self.app.on(socket)?;
        let launcher = mac.or_else(|| lock(&self.other_apps).clone())?;
        Some(launcher.registered(&app))
    }

    pub(crate) fn set_browser_app(&self, app: Option<BrowserApp>) -> Result<(), ErrorBody> {
        if let Some(app) = &app {
            self.check_app(app)
                .map_err(|why| err(ErrorCode::BadRequest, &why))?;
        }
        self.app
            .set(app)
            .map_err(|e| err(ErrorCode::Engine, &format!("the app cannot be kept: {e}")))
    }

    fn check_app(&self, app: &BrowserApp) -> Result<(), String> {
        let (program, socket) = (app.program.display(), app.socket.display());
        if !app.program.is_absolute() || !app.socket.is_absolute() {
            return Err("name the program and its socket by absolute paths".into());
        }
        if app.program.is_dir() {
            return Err(format!(
                "{program} is a directory; name the program in it, for a macOS app the file in Contents/MacOS"
            ));
        }
        if !app.program.is_file() {
            return Err(format!("there is no program at {program}"));
        }
        let own = self
            .launcher(None)
            .or_else(|| lock(&self.other_apps).clone());
        let taken = |own: &Path| local::same(own, &app.socket);
        if own.is_some_and(|own| taken(&own.socket) || taken(&own.instance)) {
            return Err(format!(
                "{socket} is Clast Browser's own; give the app another socket"
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(dir: &Path) -> BrowserApp {
        BrowserApp {
            program: dir.join("app"),
            args: vec!["--quiet".into()],
            socket: dir.join("app.sock"),
        }
    }

    #[test]
    fn a_registered_app_is_read_back_until_it_is_reset() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let registered = Registered::load(&state);
        assert_eq!(registered.get(), None);
        registered.set(None).unwrap();
        registered.set(Some(app(dir.path()))).unwrap();
        assert_eq!(Registered::load(&state).get(), Some(app(dir.path())));
        registered.set(None).unwrap();
        assert_eq!(registered.get(), None);
        assert_eq!(Registered::load(&state).get(), None);
    }

    /// Workspaces stay with an app that is no longer chosen, so its program
    /// is kept, and changes only with a registration that was written.
    #[test]
    fn every_app_is_known_as_it_was_last_registered() {
        let dir = tempfile::tempdir().unwrap();
        let registered = Registered::load(dir.path());
        let first = app(dir.path());
        let other = BrowserApp {
            socket: dir.path().join("other.sock"),
            ..first.clone()
        };
        let moved = BrowserApp {
            program: dir.path().join("moved"),
            ..first.clone()
        };
        registered.set(Some(first.clone())).unwrap();
        registered.set(Some(other.clone())).unwrap();
        let blocked = dir.path().join("browser-app.json.tmp");
        std::fs::create_dir(&blocked).unwrap();
        assert!(registered.set(Some(moved.clone())).is_err());
        assert_eq!(registered.get(), Some(other.clone()));
        assert_eq!(registered.on(&first.socket), Some(first.clone()));
        std::fs::remove_dir(&blocked).unwrap();
        registered.set(Some(moved.clone())).unwrap();
        registered.set(None).unwrap();
        for known in [registered, Registered::load(dir.path())] {
            assert_eq!(known.get(), None);
            assert_eq!(known.on(&first.socket), Some(moved.clone()));
            assert_eq!(known.on(&other.socket), Some(other.clone()));
        }
    }

    /// Another account could have named the program in it.
    #[cfg(unix)]
    #[test]
    fn a_file_others_can_open_is_not_used() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let registered = Registered::load(dir.path());
        registered.set(Some(app(dir.path()))).unwrap();
        let mode = std::fs::Permissions::from_mode(0o666);
        std::fs::set_permissions(dir.path().join(FILE), mode).unwrap();
        assert_eq!(Registered::load(dir.path()).get(), None);
    }
}
