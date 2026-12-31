//! `clast-browser install-service` and `uninstall-service` (#933): the
//! operating system holds the service's socket and starts
//! `clast-browser serve` on the first connection, so no client has to start
//! it. The service still exits when unused (`service.exit_idle_after`); the
//! socket stays, and the next connection starts it again. Without the units
//! the clients' own start ([`crate::Endpoint::ensure_service`]) stays.
//!
//! - macOS: a LaunchAgent, `~/Library/LaunchAgents/<label>.plist`, whose
//!   `Sockets` entry is the socket (`SockPathName`, mode 0600). It also
//!   loads at login.
//! - Linux: `~/.config/systemd/user/clast-browser-<hash>.socket` and
//!   `.service` (`ListenStream=`, `Accept=no`), enabled with
//!   `sockets.target`.
//!
//! The units are named by the state dir and the socket together, so an
//! uninstall for another socket finds none and stops nothing.
//! Installing over a running service stops it first, and so does
//! uninstalling; either refuses while the service holds sessions. Neither
//! touches the state dir's contents.

use std::fs::TryLockError;
use std::path::{Path, PathBuf};

use clast_browser_os::files::Private as _;
use clast_browser_protocol::{ErrorBody, ErrorCode};

use crate::start::{self, Probe};
use crate::{Error, Result, file_error};

/// The socket's entry under the plist's `Sockets`; the daemon asks launchd
/// for it by this name.
#[cfg(target_os = "macos")]
const LAUNCHD_SOCKET: &str = "Listener";

/// Writes and loads the units, and checks that a connection starts the
/// service. Returns the files written.
pub(crate) async fn install(
    socket: &Path,
    state_dir: &Path,
    daemon: &Path,
) -> Result<Vec<PathBuf>> {
    let (socket, state_dir) = (
        std::path::absolute(socket)?,
        std::path::absolute(state_dir)?,
    );
    let daemon = start::usable(daemon).await?;
    let units = Units::new(&state_dir, &socket)?;
    let mut argv = vec![daemon.clone().into_os_string()];
    argv.extend(start::serve_args(&daemon).iter().map(Into::into));
    argv.extend([
        "--socket".into(),
        socket.clone().into_os_string(),
        "--state-dir".into(),
        state_dir.clone().into_os_string(),
    ]);
    // Refused values fail here, before a working install is touched. The
    // unit files hold text: a path that is not UTF-8 would change.
    if let Some(arg) = argv.iter().find(|a| a.to_str().is_none()) {
        return Err(Error::Protocol(format!(
            "a service unit cannot hold the path {arg:?}: it is not UTF-8"
        )));
    }
    let files = units.render(&argv, &socket, &state_dir)?;
    let _lock = start::StartLock::take(&state_dir).await?;
    free(&socket, &state_dir, &units).await?;
    let _ = std::fs::remove_file(&socket);
    let written: Vec<PathBuf> = files.iter().map(|(path, _)| path.clone()).collect();
    let mut loading = false;
    let publish = async {
        write_bytes(
            &daemon_record(&state_dir, &socket),
            daemon.as_os_str().as_encoded_bytes(),
        )?;
        for (path, text) in &files {
            write_file(path, text)?;
        }
        loading = true;
        load_and_check(&units, &socket, &state_dir).await
    };
    if let Err(e) = publish.await {
        // Partial units, or units that start no usable service, would
        // answer every connection and keep the clients from starting one
        // themselves: remove them.
        // Stopped like an uninstall, so a session a client opened on the new
        // service meanwhile is kept. Units still loaded keep their files
        // and socket, so a later uninstall finds them. Files that could not
        // be written loaded nothing.
        if loading && let Err(unload) = stop_installed(&socket, &state_dir, &units).await {
            return Err(Error::Protocol(format!(
                "{e}; and removing the new units failed: {unload}"
            )));
        }
        if let Err(remove) = blocking(&units, Units::remove).await {
            return Err(Error::Protocol(format!(
                "{e}; and removing the new unit files failed: {remove}"
            )));
        }
        let _ = std::fs::remove_file(daemon_record(&state_dir, &socket));
        let _ = std::fs::remove_file(&socket);
        return Err(e);
    }
    Ok(written)
}

/// Loads the units and checks that the first connection starts a service
/// this client can use. The manager may put the socket in place just after
/// loading them.
async fn load_and_check(units: &Units, socket: &Path, state_dir: &Path) -> Result<()> {
    blocking(units, Units::load).await?;
    let deadline = std::time::Instant::now() + start::START_TIMEOUT;
    let mut pause = start::Pause::new();
    loop {
        let probe = start::probe(socket).await;
        match &probe {
            Ok(Probe::Running(status)) if status.speaks_ours() => return Ok(()),
            Ok(Probe::Running(status)) => {
                return Err(Error::Protocol(format!(
                    "the service {} starts ({}, protocol {}-{}) cannot serve this client (protocol {}); install a matching clast-browser",
                    units.describe(),
                    status.build,
                    status.protocol_min,
                    status.protocol_max,
                    clast_browser_protocol::PROTOCOL_VERSION,
                )));
            }
            _ => {}
        }
        if std::time::Instant::now() > deadline {
            return Err(Error::Protocol(format!(
                "a connection to {} did not start the service of {} ({probe:?}); see {}",
                socket.display(),
                units.describe(),
                units.logs(state_dir),
            )));
        }
        pause.after(&probe).await;
    }
}

/// Stops and removes the units. Returns the files removed: none when
/// nothing was installed.
pub(crate) async fn uninstall(socket: &Path, state_dir: &Path) -> Result<Vec<PathBuf>> {
    let (socket, state_dir) = (
        std::path::absolute(socket)?,
        std::path::absolute(state_dir)?,
    );
    let units = Units::new(&state_dir, &socket)?;
    if !units.installed()? {
        return Ok(Vec::new());
    }
    let _lock = start::StartLock::take(&state_dir).await?;
    stop_installed(&socket, &state_dir, &units).await?;
    let removed = blocking(&units, Units::remove).await?;
    let _ = std::fs::remove_file(daemon_record(&state_dir, &socket));
    let _ = std::fs::remove_file(&socket);
    Ok(removed)
}

/// Leaves the socket path free for the service manager: unloads installed
/// units and stops a service a client started, unless it holds sessions.
async fn free(socket: &Path, state_dir: &Path, units: &Units) -> Result<()> {
    if units.installed()? {
        stop_installed(socket, state_dir, units).await?;
    }
    match start::probe(socket).await? {
        Probe::Absent => Ok(()),
        Probe::Running(_) => match start::request_stop(socket, state_dir, None).await? {
            Ok(_) => wait_gone(socket).await,
            Err(refused) => Err(busy(refused)),
        },
        Probe::Legacy => Err(Error::Protocol(format!(
            "a clast-browserd from before `status` serves {}; stop it, then install again",
            socket.display()
        ))),
    }
}

/// Stops the service the units started and unloads them, so the manager
/// starts no other. The service itself refuses the stop while it holds
/// sessions, so none is created between the check and the stop.
///
/// Until the units are unloaded the manager may start another service on a
/// new connection. The service's own one-instance lock, `<state dir>/lock`,
/// is held meanwhile, so such a service exits before it accepts any.
///
/// The lock also tells a live service that answers too late from one that
/// cannot start. The manager starts the latter again and again while a
/// connection waits, so it often reports it as running.
async fn stop_installed(socket: &Path, state_dir: &Path, units: &Units) -> Result<()> {
    let mut unanswered = None;
    for _ in 0..3 {
        // Wake it first: a service the manager starts on this connection
        // writes a new owner token, and the stop must carry that one.
        let _ = start::probe(socket).await;
        let token = match start::request_stop(socket, state_dir, None).await {
            Ok(Ok(token)) => Some(token),
            Ok(Err(refused)) => return Err(busy(refused)),
            // No answer: go on only when no live service holds the lock.
            Err(e) => {
                unanswered = Some(e);
                None
            }
        };
        if let Some(lock) = instance_lock(state_dir, token.as_deref()).await? {
            // The unload owns the lock: cancelling this call leaves it held
            // until the unload is done.
            return blocking(units, move |u| {
                let _lock = lock;
                u.unload()
            })
            .await;
        }
        // A service has the lock, a new one or one that was slow to answer:
        // stop that one, with its check.
    }
    Err(unanswered.unwrap_or_else(|| {
        Error::Protocol("the service kept starting again while it was being stopped".into())
    }))
}

/// Takes the service's instance lock once the service that agreed to stop, as
/// the owner of `token`, has exited. `None` when a new service took it first,
/// which it shows by writing another owner token. Without a `token` no service
/// agreed to stop, and `None` means one still holds the lock.
async fn instance_lock(state_dir: &Path, token: Option<&str>) -> Result<Option<std::fs::File>> {
    let path = state_dir.join("lock");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .private()
        .open(&path)
        .map_err(|e| file_error(&path, e))?;
    let wait = match token {
        Some(_) => start::START_TIMEOUT,
        None => start::PROBE_TIMEOUT,
    };
    let deadline = std::time::Instant::now() + wait;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(Some(file)),
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(e)) => return Err(file_error(&path, e)),
        }
        let current = std::fs::read_to_string(state_dir.join("owner-token")).ok();
        if token.is_some_and(|t| current.as_deref().is_some_and(|c| c != t))
            || std::time::Instant::now() > deadline
        {
            return Ok(None);
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
}

/// The binary the installed units start, when units for this state dir
/// and socket are installed. Clients compare the running service with it,
/// not with the binary they would start themselves: the manager only ever
/// starts this one.
pub(crate) fn installed_daemon(socket: &Path, state_dir: &Path) -> Option<PathBuf> {
    if !Units::new(state_dir, socket).ok()?.installed().ok()? {
        return None;
    }
    // `install` refuses a path that is not UTF-8.
    let daemon = std::fs::read_to_string(daemon_record(state_dir, socket)).ok()?;
    Some(daemon.into())
}

/// Why the service manager cannot start `program`, the one of the installed
/// units: it is missing or does not run.
pub(crate) async fn broken(program: &Path) -> Option<Error> {
    let why = match start::resolve(program) {
        None => "is missing".to_owned(),
        Some(program) => start::unusable(&program).await?,
    };
    Some(Error::Binary(format!(
        "{} {why}; the installed browser service starts from this file: put it back, or run `clast-browser install-service` with another clast-browser",
        program.display()
    )))
}

/// Whether `error` says that the service gave no answer.
pub(crate) fn unanswered(error: &Error) -> bool {
    matches!(error, Error::Protocol(_)) || start::cut_off(error)
}

/// Why the installed service gave no answer, when `error` says that it did
/// not. Any other `error` stays.
pub(crate) async fn explain(error: Error, socket: &Path, state_dir: &Path) -> Error {
    if !unanswered(&error) {
        return error;
    }
    let Some(program) = installed_daemon(socket, state_dir) else {
        return error;
    };
    match (broken(&program).await, Units::new(state_dir, socket)) {
        (Some(broken), _) => broken,
        (None, Ok(units)) => Error::Protocol(format!(
            "the browser service of {} does not answer ({error}); see {}",
            units.describe(),
            units.logs(state_dir),
        )),
        (None, Err(_)) => error,
    }
}

/// Where install records the units' binary.
fn daemon_record(state_dir: &Path, socket: &Path) -> PathBuf {
    state_dir.join(format!("{}.daemon", unit_name(state_dir, socket)))
}

/// Runs a service-manager command off the async runtime: `systemctl stop`
/// may wait out the unit's stop timeout.
async fn blocking<T: Send + 'static>(
    units: &Units,
    f: impl FnOnce(&Units) -> Result<T> + Send + 'static,
) -> Result<T> {
    let units = units.clone();
    tokio::task::spawn_blocking(move || f(&units))
        .await
        .map_err(|e| Error::Protocol(e.to_string()))?
}

/// Waits until the stopped service's socket stops answering.
async fn wait_gone(socket: &Path) -> Result<()> {
    let deadline = std::time::Instant::now() + start::START_TIMEOUT;
    while !matches!(start::probe(socket).await, Ok(Probe::Absent)) {
        if std::time::Instant::now() > deadline {
            return Err(Error::Protocol(
                "the running service did not exit after agreeing to stop".into(),
            ));
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    Ok(())
}

/// The service's refusal to stop, which names its sessions.
fn busy(refused: ErrorBody) -> Error {
    Error::Rejected(ErrorBody {
        code: ErrorCode::ServiceBusy,
        message: format!(
            "{}; end them with `clast-browser sessions end ID`, then try again",
            refused.message
        ),
    })
}

/// `clast-browser-<hash>` of the state dir and the socket.
fn unit_name(state_dir: &Path, socket: &Path) -> String {
    let mut both = state_dir.as_os_str().to_owned();
    both.push("\0");
    both.push(socket.as_os_str());
    start::unit_name(Path::new(&both))
}

/// Runs `program args`, failing with its output.
#[cfg(unix)]
fn run(program: &str, args: &[&str]) -> Result<()> {
    let mut cmd = std::process::Command::new(program);
    cmd.args(args);
    start::run_quietly(cmd, &format!("{program} {}", args.join(" "))).map_err(Error::Protocol)
}

#[cfg(unix)]
fn home() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| Error::Protocol("HOME is not set".into()))
}

#[cfg(target_os = "macos")]
#[derive(Clone)]
struct Units {
    label: String,
    plist: PathBuf,
}

#[cfg(target_os = "macos")]
impl Units {
    fn new(state_dir: &Path, socket: &Path) -> Result<Self> {
        let label = format!("dev.clast.browser.socket.{}", unit_name(state_dir, socket));
        let plist = home()?
            .join("Library/LaunchAgents")
            .join(format!("{label}.plist"));
        Ok(Self { label, plist })
    }

    fn domain() -> String {
        // SAFETY: getuid has no preconditions.
        format!("gui/{}", unsafe { libc::getuid() })
    }

    fn installed(&self) -> Result<bool> {
        exists(&self.plist)
    }

    /// Each unit file and its text.
    fn render(
        &self,
        argv: &[std::ffi::OsString],
        socket: &Path,
        state_dir: &Path,
    ) -> Result<Vec<(PathBuf, String)>> {
        let argv: Vec<&std::ffi::OsStr> = argv.iter().map(|a| a.as_os_str()).collect();
        let plist = start::launchd_plist(
            &self.label,
            &argv,
            &state_dir.join(start::LOG),
            &start::daemon_env(),
            Some((LAUNCHD_SOCKET, socket)),
        );
        Ok(vec![(self.plist.clone(), plist)])
    }

    fn load(&self) -> Result<()> {
        run(
            "launchctl",
            &["bootstrap", &Self::domain(), &self.plist.to_string_lossy()],
        )
    }

    fn target(&self) -> String {
        format!("{}/{}", Self::domain(), self.label)
    }

    /// Stops the service it started, if running, and closes the socket. A
    /// failure counts only while the job is still loaded.
    fn unload(&self) -> Result<()> {
        match run("launchctl", &["bootout", &self.target()]) {
            Err(e) if run("launchctl", &["print", &self.target()]).is_ok() => Err(e),
            _ => Ok(()),
        }
    }

    /// None when an install that failed had not written it yet.
    fn remove(&self) -> Result<Vec<PathBuf>> {
        if !self.installed()? {
            return Ok(Vec::new());
        }
        std::fs::remove_file(&self.plist).map_err(|e| file_error(&self.plist, e))?;
        Ok(vec![self.plist.clone()])
    }

    fn describe(&self) -> String {
        format!("the launchd agent {}", self.label)
    }

    fn logs(&self, state_dir: &Path) -> String {
        state_dir.join(start::LOG).display().to_string()
    }
}

#[cfg(target_os = "linux")]
#[derive(Clone)]
struct Units {
    name: String,
    dir: PathBuf,
}

#[cfg(target_os = "linux")]
impl Units {
    fn new(state_dir: &Path, socket: &Path) -> Result<Self> {
        let config = match std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
            Some(dir) => PathBuf::from(dir),
            None => home()?.join(".config"),
        };
        Ok(Self {
            name: unit_name(state_dir, socket),
            dir: config.join("systemd/user"),
        })
    }

    fn files(&self) -> [PathBuf; 2] {
        [
            self.dir.join(format!("{}.socket", self.name)),
            self.dir.join(format!("{}.service", self.name)),
        ]
    }

    fn installed(&self) -> Result<bool> {
        let [socket, service] = self.files();
        Ok(exists(&socket)? || exists(&service)?)
    }

    /// Each unit file and its text.
    fn render(
        &self,
        argv: &[std::ffi::OsString],
        socket: &Path,
        state_dir: &Path,
    ) -> Result<Vec<(PathBuf, String)>> {
        let [socket_unit, service_unit] = self.files();
        let (socket_text, service_text) =
            systemd_units(&self.name, argv, socket, state_dir, &start::daemon_env())?;
        Ok(vec![
            (socket_unit, socket_text),
            (service_unit, service_text),
        ])
    }

    fn load(&self) -> Result<()> {
        run("systemctl", &["--user", "daemon-reload"])?;
        run(
            "systemctl",
            &[
                "--user",
                "enable",
                "--now",
                &format!("{}.socket", self.name),
            ],
        )
    }

    /// A failure is ignored only once systemd reports both units neither
    /// running nor enabled; an unreachable manager reports nothing.
    fn unload(&self) -> Result<()> {
        let socket = format!("{}.socket", self.name);
        let service = format!("{}.service", self.name);
        let failed = run("systemctl", &["--user", "disable", "--now", &socket])
            .and(run("systemctl", &["--user", "stop", &service]));
        match failed {
            Err(e) if !(settled(&socket) && settled(&service)) => Err(e),
            _ => Ok(()),
        }
    }

    fn remove(&self) -> Result<Vec<PathBuf>> {
        let mut removed = Vec::new();
        for file in self.files() {
            if exists(&file)? {
                std::fs::remove_file(&file).map_err(|e| file_error(&file, e))?;
                removed.push(file);
            }
        }
        if removed.is_empty() {
            return Ok(removed);
        }
        let _ = run("systemctl", &["--user", "daemon-reload"]);
        // A unit that ended failed stays listed until its state is reset.
        let socket = format!("{}.socket", self.name);
        let service = format!("{}.service", self.name);
        let _ = run("systemctl", &["--user", "reset-failed", &socket, &service]);
        Ok(removed)
    }

    fn describe(&self) -> String {
        format!("{}.socket", self.name)
    }

    fn logs(&self, _: &Path) -> String {
        format!("`journalctl --user -u {}`", self.name)
    }
}

/// Whether systemd reports `unit` neither running nor enabled.
#[cfg(target_os = "linux")]
fn settled(unit: &str) -> bool {
    let Ok(out) = std::process::Command::new("systemctl")
        .args([
            "--user",
            "show",
            "-p",
            "ActiveState",
            "-p",
            "UnitFileState",
            unit,
        ])
        .output()
    else {
        return false;
    };
    if !out.status.success() {
        return false;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let value = |key: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(key)?.strip_prefix('='))
            .map(str::to_owned)
    };
    matches!(value("ActiveState").as_deref(), Some("inactive" | "failed"))
        && !value("UnitFileState").is_some_and(|s| s.starts_with("enabled") || s == "linked")
}

/// The `.socket` and `.service` units for `argv`.
#[cfg(any(target_os = "linux", test))]
fn systemd_units(
    name: &str,
    argv: &[std::ffi::OsString],
    socket: &Path,
    state_dir: &Path,
    env: &[(String, String)],
) -> Result<(String, String)> {
    // A line break would end the setting and start another; in the
    // unquoted paths, systemd also decodes backslash escapes.
    let paths = [socket, state_dir].map(|p| p.to_string_lossy().into_owned());
    if let Some(path) = paths.iter().find(|p| p.contains('\\')) {
        return Err(Error::Protocol(format!(
            "a systemd unit cannot hold the path {path:?}: it has a backslash"
        )));
    }
    // systemd strips the whitespace around a setting's value.
    if let Some(path) = paths.iter().find(|p| p.trim() != p.as_str()) {
        return Err(Error::Protocol(format!(
            "a systemd unit cannot hold the path {path:?}: it starts or ends with whitespace"
        )));
    }
    // systemd expands no variables in the program path, so `$$` would stay.
    if let Some(program) = argv.first().filter(|p| p.to_string_lossy().contains('$')) {
        return Err(Error::Protocol(format!(
            "a systemd unit cannot start {program:?}: its path has a `$`"
        )));
    }
    let values = argv
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .chain(paths)
        .chain(env.iter().map(|(k, v)| format!("{k}={v}")));
    for value in values {
        if value.contains(['\n', '\r']) {
            return Err(Error::Protocol(format!(
                "a systemd unit cannot hold a line break: {value:?}"
            )));
        }
    }
    // systemd.syntax(7): specifiers expand everywhere, variables only in
    // ExecStart.
    let quote = |s: &str| {
        let s = s
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('%', "%%");
        format!("\"{s}\"")
    };
    let state = state_dir.to_string_lossy().replace('%', "%%");
    let exec: Vec<String> = argv
        .iter()
        .map(|a| quote(&a.to_string_lossy().replace('$', "$$")))
        .collect();
    let vars: String = env
        .iter()
        .map(|(k, v)| format!("Environment={}\n", quote(&format!("{k}={v}"))))
        .collect();
    // FlushPending: a connection that a service left waiting when it ended
    // would start the next one, without an end when none can start (#1253).
    // Clients ask again.
    let socket_unit = format!(
        "[Unit]\nDescription=Clast Browser service socket for {state}\n\n\
         [Socket]\nListenStream={}\nSocketMode=0600\nAccept=no\nRemoveOnStop=yes\nFlushPending=yes\n\n\
         [Install]\nWantedBy=sockets.target\n",
        socket.to_string_lossy().replace('%', "%%"),
    );
    let service_unit = format!(
        "[Unit]\nDescription=Clast Browser service for {state}\nRequires={name}.socket\nAfter={name}.socket\n\
         StartLimitIntervalSec=0\n\n\
         [Service]\nExecStart={}\n{vars}",
        exec.join(" "),
    );
    Ok((socket_unit, service_unit))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
#[derive(Clone)]
struct Units;

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
impl Units {
    fn new(_: &Path, _: &Path) -> Result<Self> {
        Err(Error::Protocol("no service manager on this OS".into()))
    }
    fn installed(&self) -> Result<bool> {
        Ok(false)
    }
    fn render(
        &self,
        _: &[std::ffi::OsString],
        _: &Path,
        _: &Path,
    ) -> Result<Vec<(PathBuf, String)>> {
        unreachable!()
    }
    fn load(&self) -> Result<()> {
        unreachable!()
    }
    fn unload(&self) -> Result<()> {
        Ok(())
    }
    fn remove(&self) -> Result<Vec<PathBuf>> {
        Ok(Vec::new())
    }
    fn describe(&self) -> String {
        String::new()
    }
    fn logs(&self, _: &Path) -> String {
        String::new()
    }
}

/// Fails for a file in a folder that this user cannot search: it may be there.
#[cfg(unix)]
fn exists(path: &Path) -> Result<bool> {
    path.try_exists().map_err(|e| file_error(path, e))
}

/// Writes `text` to `path` in one rename.
fn write_file(path: &Path, text: &str) -> Result<()> {
    write_bytes(path, text.as_bytes())
}

fn write_bytes(path: &Path, text: &[u8]) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| file_error(dir, e))?;
    }
    let mut partial = path.as_os_str().to_owned();
    partial.push(format!(".{}.tmp", std::process::id()));
    std::fs::write(&partial, text)
        .and_then(|()| std::fs::rename(&partial, path))
        .map_err(|e| file_error(path, e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn units_differ_by_socket_as_well_as_state_dir() {
        let name = |state: &str, socket: &str| unit_name(Path::new(state), Path::new(socket));
        assert_eq!(name("/s", "/s/a.sock"), name("/s", "/s/a.sock"));
        assert_ne!(name("/s", "/s/a.sock"), name("/s", "/s/b.sock"));
        assert_ne!(name("/s", "/s/a.sock"), name("/t", "/s/a.sock"));
    }

    #[test]
    fn a_line_break_never_reaches_a_systemd_unit() {
        let argv = ["/bin/clast-browser"].map(std::ffi::OsString::from);
        let unit = |socket: &str, env: &[(String, String)]| {
            systemd_units("u", &argv, Path::new(socket), Path::new("/state"), env)
        };
        assert!(unit("/s.sock", &[]).is_ok());
        let dollar = ["/opt/$x/clast-browser"].map(std::ffi::OsString::from);
        assert!(systemd_units("u", &dollar, Path::new("/s"), Path::new("/t"), &[]).is_err());
        assert!(unit("/s.sock\nExecStartPre=/bin/evil", &[]).is_err());
        assert!(
            unit("/a\\tb.sock", &[]).is_err(),
            "systemd would decode \\t"
        );
        assert!(
            unit("/tmp/b.sock ", &[]).is_err(),
            "systemd would strip the space"
        );
        let env = [("CLAST_BROWSER_X".to_owned(), "a\r\nb".to_owned())];
        assert!(unit("/s.sock", &env).is_err());
    }

    #[test]
    fn systemd_units_quote_paths_and_take_the_socket() {
        let argv = [
            "/opt/my tools/clast-browser",
            "serve",
            "--socket",
            "/s/100%.sock",
            "--state-dir",
            "/$HOME",
        ]
        .map(std::ffi::OsString::from);
        let env = [("CLAST_BROWSER_X".to_owned(), "a \"b\" $c".to_owned())];
        let (socket, service) = systemd_units(
            "clast-browser-1234",
            &argv,
            Path::new("/s/100%.sock"),
            Path::new("/state"),
            &env,
        )
        .unwrap();
        assert!(socket.contains("ListenStream=/s/100%%.sock\n"), "{socket}");
        assert!(socket.contains("Accept=no\n") && socket.contains("SocketMode=0600\n"));
        assert!(socket.contains("WantedBy=sockets.target\n"));
        assert!(socket.contains("FlushPending=yes\n"), "{socket}");
        assert!(
            service.contains(
                "ExecStart=\"/opt/my tools/clast-browser\" \"serve\" \"--socket\" \"/s/100%%.sock\" \"--state-dir\" \"/$$HOME\"\n"
            ),
            "{service}"
        );
        assert!(service.contains("Requires=clast-browser-1234.socket\n"));
        // Each idle exit and connection is a start; no rate limit applies.
        assert!(service.contains("StartLimitIntervalSec=0\n"), "{service}");
        assert!(
            service.contains("Environment=\"CLAST_BROWSER_X=a \\\"b\\\" $c\"\n"),
            "{service}"
        );
    }
}
