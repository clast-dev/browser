//! The registered browser app (#532): the app the person chose to show the
//! agents' visible windows and to host WebKit workspaces, in place of Clast
//! Browser. One file in the state directory names it; without the file it is
//! Clast Browser, found beside the service.

use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use clast_browser_os::files::{self, Private as _};
use clast_browser_protocol::{BrowserApp, ErrorBody, ErrorCode};

use crate::{Service, err, lock, webkit_host::Launcher};

const FILE: &str = "browser-app.json";

pub(crate) struct Registered {
    path: PathBuf,
    app: Mutex<Option<BrowserApp>>,
}

impl Registered {
    pub(crate) fn load(state_dir: &Path) -> Self {
        let path = state_dir.join(FILE);
        let app = match read(&path) {
            Ok(app) => Some(app),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => {
                let path = path.display();
                eprintln!("clast-browserd: {path}: {e}; Clast Browser is the browser app");
                None
            }
        };
        Self {
            path,
            app: Mutex::new(app),
        }
    }

    pub(crate) fn get(&self) -> Option<BrowserApp> {
        lock(&self.app).clone()
    }

    /// Registers `app` on the disk, then for this service.
    fn set(&self, app: Option<BrowserApp>) -> io::Result<()> {
        let mut registered = lock(&self.app);
        match &app {
            Some(app) => self.write(app)?,
            None => match std::fs::remove_file(&self.path) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                _ => {}
            },
        }
        *registered = app;
        Ok(())
    }

    fn write(&self, app: &BrowserApp) -> io::Result<()> {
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
        file.write_all(&serde_json::to_vec(app)?)?;
        file.sync_all()?;
        std::fs::rename(&temporary, &self.path)
    }
}

/// The app in the file, which must be this user's alone: it names a program
/// to start.
fn read(path: &Path) -> io::Result<BrowserApp> {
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

    /// How to reach the registered `app`, or the Mac app for `None`.
    pub(crate) fn launcher(&self, app: Option<&BrowserApp>) -> Option<Launcher> {
        let mac = lock(&self.webkit).clone();
        match app {
            Some(app) => mac
                .or_else(|| lock(&self.other_apps).clone())
                .map(|launcher| launcher.registered(&self.as_registered_last(app))),
            None => mac,
        }
    }

    /// `app` with the program it was last registered with: the socket says
    /// which app it is, so one that moved keeps its workspaces.
    fn as_registered_last(&self, app: &BrowserApp) -> BrowserApp {
        let now = self.app.get().filter(|now| now.socket == app.socket);
        now.or_else(|| self.spaces.app_on(&app.socket))
            .unwrap_or_else(|| app.clone())
    }

    pub(crate) fn set_browser_app(&self, app: Option<BrowserApp>) -> Result<(), ErrorBody> {
        if let Some(app) = &app {
            self.check_app(app)
                .map_err(|why| err(ErrorCode::BadRequest, &why))?;
        }
        let kept = |e| err(ErrorCode::Engine, &format!("the app cannot be kept: {e}"));
        if let Some(app) = &app {
            self.spaces.app_moved(app).map_err(kept)?;
        }
        self.app.set(app).map_err(kept)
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
        if own.is_some_and(|own| [&own.socket, &own.instance].contains(&&app.socket)) {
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
