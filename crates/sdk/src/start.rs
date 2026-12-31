//! Starting the service when no one has (#925). [`Endpoint::ensure_service`]
//! asks the socket for the service's [`ServerMessage::Status`]; when nothing
//! answers, it takes `<state dir>/start.lock`, asks again, and starts
//! `clast-browser serve` outside the caller's process tree, then waits until it
//! answers. Two clients starting at once start one service: the second
//! finds the first one's service once it holds the lock.
//!
//! A service that exits closes its socket first and keeps its own locks
//! until its browsers are closed, and a second one would exit at once. So
//! the start waits for that lock (#518).
//!
//! The service must outlive the agent that started it:
//! - Linux: a transient user unit (`systemd-run --user`). On a host where
//!   every agent runs in its own scope with `KillMode=control-group`, a
//!   plain child dies with the agent. Without a user manager it falls back
//!   to `setsid` and says so in `<state dir>/service.log`; that child still
//!   dies with the agent's cgroup.
//! - macOS: a launchd user agent (`launchctl bootstrap gui/<uid>`), else
//!   `setsid`.
//! - Windows: a process without a console, outside the caller's job where
//!   that job allows it. `<state dir>/service.log` says so.
//!
//! A running service of another build is replaced only while it holds no
//! session and is not newer than the client's; with sessions the client uses
//! it when their protocols overlap, and otherwise fails with
//! [`ErrorCode::ServiceOutdated`] naming them.
//!
//! `CLAST_BROWSERD` names the daemon; by default it is the running
//! executable when that is `clast-browser`, so client and service are one
//! build, else `clast-browserd` or `clast-browser` next to it, else
//! `clast-browser` on `PATH`, else `clast-browserd` there. It starts as
//! `clast-browser serve`, whatever its file is called; only a name that
//! starts with `clast-browserd`, the old daemon's, gets the flags alone.
//! `CLAST_BROWSER_AUTOSTART=off` turns starting off. A daemon that is
//! missing, too old or of another protocol fails with [`Error::Binary`].
//!
//! With units from `clast-browser install-service` (#933, unit.rs) the
//! operating system answers every connection and starts the service
//! itself, so nothing here starts one; a replaced service comes back from
//! the OS, which [`stop`] recognizes by its new owner token.
//!
//! [`Endpoint::ensure_service`]: crate::Endpoint::ensure_service

use std::fs::TryLockError;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use clast_browser_os::files::{self, Private as _};
use clast_browser_os::local::Stream;
use clast_browser_os::process;
use clast_browser_protocol::{
    BUILD_ID, ClientMessage, ErrorBody, ErrorCode, PROTOCOL_VERSION, ServerMessage, exe_build,
    older_build,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::{Error, Result, file_error};

/// The newest protocol this build knows. A service speaking a newer one
/// comes from a newer build.
const NEWEST_PROTOCOL: u32 = clast_browser_protocol::v4::PROTOCOL_VERSION;

/// How long a started service gets to answer, and an old one to go.
pub(crate) const START_TIMEOUT: Duration = Duration::from_secs(20);
/// How long a status probe waits for its answer.
pub(crate) const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// What [`crate::Endpoint::ensure_service`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ensured {
    /// A service was already running, and this client can use it.
    Running,
    /// No service answered; this call started one.
    Started,
    /// A service of another build held no session; this call stopped it
    /// and started its own.
    Restarted,
    /// Starting is off (`CLAST_BROWSER_AUTOSTART=off`).
    Off,
}

/// What a running service said about itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Status {
    pub protocol_min: u32,
    pub protocol_max: u32,
    pub build: String,
    pub sessions: Vec<String>,
}

#[derive(Debug)]
pub(crate) enum Probe {
    /// Nothing listens: no socket file, or a dead service's.
    Absent,
    /// A service from before `status`: it refuses the probe. Used as is.
    Legacy,
    Running(Status),
}

/// What to do about a running service.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Plan {
    Use,
    /// Another build with no session: stop it and start this client's.
    Restart,
    /// No common protocol, and sessions keep it running.
    Outdated(Vec<String>),
}

impl Status {
    pub(crate) fn speaks_ours(&self) -> bool {
        (self.protocol_min..=self.protocol_max).contains(&PROTOCOL_VERSION)
    }

    /// `daemon` is the [`exe_build`] of the daemon this client would start;
    /// `None` when there is none, so nothing can replace the service.
    /// A service of a newer build ([`older_build`]) or protocol than this
    /// client is never replaced by it, or an agent's outdated MCP server
    /// would take the browser back to its build (#403); nor is one with
    /// sessions.
    pub(crate) fn plan(&self, daemon: Option<&str>) -> Plan {
        let ours = self.speaks_ours();
        // A client outside `clast-browser` puts its own build id on the
        // daemon's file, so the file alone tells whether it is the same one.
        let same_file = |d: &str| {
            d.rsplit_once('+')
                .is_some_and(|(_, file)| self.build.ends_with(&format!("+{file}")))
        };
        let keep = self.build == BUILD_ID
            || daemon.is_none_or(|d| same_file(d) || older_build(d, &self.build).is_some());
        if ours && keep {
            return Plan::Use;
        }
        if self.sessions.is_empty() && self.protocol_max <= NEWEST_PROTOCOL {
            return Plan::Restart;
        }
        if ours {
            Plan::Use
        } else {
            Plan::Outdated(self.sessions.clone())
        }
    }
}

fn outdated(status: &Status) -> Error {
    let why = if status.sessions.is_empty() || status.protocol_min > NEWEST_PROTOCOL {
        "and it is newer than this client; update the client".to_owned()
    } else {
        format!(
            "and these sessions keep it from being restarted: {}; try again once they have ended",
            status.sessions.join(", ")
        )
    };
    Error::Service(ErrorBody {
        code: ErrorCode::ServiceOutdated,
        message: format!(
            "the running clast-browserd ({}, protocol {}-{}) cannot serve this client (protocol {PROTOCOL_VERSION}), {why}",
            status.build, status.protocol_min, status.protocol_max,
        ),
    })
}

/// One `status` round trip.
pub(crate) async fn probe(socket: &Path) -> Result<Probe> {
    let stream = match Stream::connect(socket).await {
        Ok(stream) => stream,
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            ) =>
        {
            return Ok(Probe::Absent);
        }
        Err(e) => return Err(e.into()),
    };
    match round_trip(stream, &ClientMessage::Status).await? {
        Some(ServerMessage::Status {
            protocol_min,
            protocol_max,
            build,
            sessions,
        }) => Ok(Probe::Running(Status {
            protocol_min,
            protocol_max,
            build,
            sessions,
        })),
        _ => Ok(Probe::Legacy),
    }
}

/// Whether the connection ended before an answer came: the service exited, or
/// its service manager dropped the connection.
pub(crate) fn cut_off(error: &Error) -> bool {
    use std::io::ErrorKind::{BrokenPipe, ConnectionAborted, ConnectionReset, UnexpectedEof};
    matches!(error, Error::Io(e) if matches!(
        e.kind(),
        BrokenPipe | ConnectionAborted | ConnectionReset | UnexpectedEof
    ))
}

/// The pauses between probes. They grow while the probes are cut off: with
/// units installed each one starts the service again, and systemd gives up a
/// socket that starts it 20 times within 2 s.
pub(crate) struct Pause(Duration);

impl Pause {
    const FIRST: Duration = Duration::from_millis(25);

    pub(crate) fn new() -> Self {
        Self(Self::FIRST)
    }

    pub(crate) async fn after(&mut self, probe: &Result<Probe>) {
        if !probe.as_ref().is_err_and(cut_off) {
            self.0 = Self::FIRST;
        }
        tokio::time::sleep(self.0).await;
        self.0 = (self.0 * 2).min(Duration::from_secs(1));
    }
}

/// [`probe`], asked again while a service that is exiting cuts it off
/// (#769). The next try finds no service, or the one that took its place.
/// None does when `installed`, the program that the service manager starts,
/// is gone or does not run.
async fn probe_past_exit(socket: &Path, installed: Option<&Path>) -> Result<Probe> {
    let deadline = Instant::now() + PROBE_TIMEOUT;
    let mut pause = Pause::new();
    let mut tries = 0;
    loop {
        tries += 1;
        let probe = probe(socket).await;
        if !probe.as_ref().is_err_and(cut_off) || Instant::now() > deadline {
            return probe;
        }
        if let Some(program) = installed {
            let broken = match resolve(program) {
                None => true,
                // Once is what a service that exits does.
                Some(program) => tries == 2 && unusable(&program).await.is_some(),
            };
            if broken {
                return probe;
            }
        }
        pause.after(&probe).await;
    }
}

/// Sends `message` and reads one answer; `None` when it is nothing this
/// client can read. A service answers everything with a line, so less than
/// one is an error.
async fn round_trip(stream: Stream, message: &ClientMessage) -> Result<Option<ServerMessage>> {
    let (read, mut write) = stream.into_split();
    let mut line = serde_json::to_string(message).map_err(|e| Error::Protocol(e.to_string()))?;
    line.push('\n');
    write.write_all(line.as_bytes()).await?;
    let mut answer = String::new();
    let mut reader = BufReader::new(read);
    let read = reader.read_line(&mut answer);
    match tokio::time::timeout(PROBE_TIMEOUT, read).await {
        Ok(Ok(_)) if answer.ends_with('\n') => Ok(serde_json::from_str(&answer).ok()),
        Ok(Ok(_)) => Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof).into()),
        Ok(Err(e)) => Err(e.into()),
        Err(_) => Err(Error::Protocol(
            "the browser service did not answer a status request".into(),
        )),
    }
}

pub(crate) async fn ensure(socket: &Path, state_dir: &Path, daemon: &Path) -> Result<Ensured> {
    if autostart_off() {
        return Ok(Ensured::Off);
    }
    // A service manager starts the daemon in another working directory.
    let (socket, state_dir) = (
        std::path::absolute(socket)?,
        std::path::absolute(state_dir)?,
    );
    let (socket, state_dir) = (socket.as_path(), state_dir.as_path());
    // With units installed (#933) the manager starts their binary, never
    // the client's: compare with that one, or every call would replace it.
    let installed = crate::unit::installed_daemon(socket, state_dir);
    let ask = async || match probe_past_exit(socket, installed.as_deref()).await {
        Err(e) => Err(crate::unit::explain(e, socket, state_dir).await),
        probe => probe,
    };
    let build = installed
        .clone()
        .or_else(|| resolve(daemon))
        .and_then(|exe| build_of(&exe));
    let build = build.as_deref();
    match ask().await? {
        Probe::Legacy => return Ok(Ensured::Running),
        Probe::Running(status) => match status.plan(build) {
            Plan::Use => return Ok(Ensured::Running),
            Plan::Outdated(_) => return Err(outdated(&status)),
            Plan::Restart => {}
        },
        Probe::Absent => {}
    }
    let _lock = StartLock::take(state_dir).await?;
    // Someone may have started or replaced it while this call waited.
    let restarted = match ask().await? {
        Probe::Legacy => return Ok(Ensured::Running),
        Probe::Absent => false,
        Probe::Running(status) => match status.plan(build) {
            Plan::Use => return Ok(Ensured::Running),
            Plan::Outdated(_) => return Err(outdated(&status)),
            Plan::Restart => {
                // The running service stays when nothing usable would take
                // its place. An installed one is the manager's to start.
                if installed.is_none() {
                    let daemon = match usable(daemon).await {
                        Err(Error::Binary(_)) if status.speaks_ours() => {
                            return Ok(Ensured::Running);
                        }
                        daemon => daemon?,
                    };
                    // That ran the npm package's script, which gives a
                    // binary npm just unpacked its release time back.
                    if status.plan(build_of(&daemon).as_deref()) == Plan::Use {
                        return Ok(Ensured::Running);
                    }
                }
                let stopped = match stop(socket, state_dir, None).await {
                    Err(e) => return Err(crate::unit::explain(e, socket, state_dir).await),
                    Ok(stopped) => stopped,
                };
                if stopped.is_err() {
                    // A session appeared after the status: keep this one
                    // if it can, as with sessions from the start.
                    return match ask().await? {
                        Probe::Running(s) if !s.speaks_ours() => Err(outdated(&s)),
                        _ => Ok(Ensured::Running),
                    };
                }
                // The service manager already started the installed one.
                if let Probe::Running(s) = ask().await? {
                    return if s.speaks_ours() {
                        Ok(Ensured::Restarted)
                    } else {
                        Err(outdated(&s))
                    };
                }
                true
            }
        },
    };
    if let Some(status) = wait_for_exit(socket).await? {
        return match (status.speaks_ours(), restarted) {
            (false, _) => Err(outdated(&status)),
            (true, true) => Ok(Ensured::Restarted),
            (true, false) => Ok(Ensured::Running),
        };
    }
    let daemon = usable(daemon).await?;
    launch(&daemon, socket, state_dir)?;
    match wait_until_running(socket, state_dir).await? {
        Probe::Running(status)
            if status.protocol_max < PROTOCOL_VERSION || status.protocol_min > NEWEST_PROTOCOL =>
        {
            // Nobody asked for this one; it would refuse a matching binary.
            let _ = stop(socket, state_dir, None).await;
            return Err(mismatched(&daemon, &status));
        }
        _ => {}
    }
    Ok(if restarted {
        Ensured::Restarted
    } else {
        Ensured::Started
    })
}

fn autostart_off() -> bool {
    std::env::var("CLAST_BROWSER_AUTOSTART").is_ok_and(|v| matches!(v.as_str(), "off" | "0"))
}

/// Asks the service to exit and waits until its socket stops answering, or
/// answers for a new service the service manager started. `spare` is the
/// caller's own hosted workspace's host token ([`ClientMessage::Stop`]).
/// The refusal naming the sessions when they keep it running.
pub(crate) async fn stop(
    socket: &Path,
    state_dir: &Path,
    spare: Option<&str>,
) -> Result<std::result::Result<(), ErrorBody>> {
    let token = match request_stop(socket, state_dir, spare).await? {
        Ok(token) => token,
        Err(busy) => return Ok(Err(busy)),
    };
    let deadline = Instant::now() + START_TIMEOUT;
    let mut pause = Pause::new();
    // A probe that races the old listener's teardown can fail mid-exchange
    // (reset, broken pipe); only a refused or missing socket means gone.
    // When a service manager holds the socket (#933) it starts a new
    // service instead, which writes a new owner token before it answers.
    let replaced = async || {
        tokio::fs::read_to_string(state_dir.join("owner-token"))
            .await
            .is_ok_and(|t| t != token)
    };
    loop {
        let probe = probe(socket).await;
        match &probe {
            Ok(Probe::Absent) => break,
            Ok(Probe::Running(_)) if replaced().await => break,
            _ => {}
        }
        if Instant::now() > deadline {
            return Err(Error::Protocol(
                "the old browser service did not exit after agreeing to stop".into(),
            ));
        }
        pause.after(&probe).await;
    }
    Ok(Ok(()))
}

/// Asks the service to exit; the service refuses while it holds sessions,
/// checked under its own lock. The owner token it was asked with, or the
/// refusal naming the sessions.
pub(crate) async fn request_stop(
    socket: &Path,
    state_dir: &Path,
    spare: Option<&str>,
) -> Result<std::result::Result<String, ErrorBody>> {
    let token = tokio::fs::read_to_string(state_dir.join("owner-token")).await?;
    let stream = Stream::connect(socket).await?;
    let message = ClientMessage::Stop {
        token: token.trim().to_owned(),
        spare: spare.map(str::to_owned),
    };
    match round_trip(stream, &message).await? {
        Some(ServerMessage::Stopping) => Ok(Ok(token)),
        Some(ServerMessage::Rejected { error }) if error.code == ErrorCode::ServiceBusy => {
            Ok(Err(error))
        }
        Some(ServerMessage::Rejected { error }) => Err(Error::Rejected(error)),
        other => Err(Error::Protocol(format!(
            "expected the service to stop, got {other:?}"
        ))),
    }
}

/// Whether a service holds `<socket>.lock`, which it takes before it
/// answers on `socket` and keeps until it has exited.
pub fn socket_locked(socket: &Path) -> bool {
    let mut path = socket.as_os_str().to_owned();
    path.push(".lock");
    std::fs::File::open(path)
        .is_ok_and(|file| matches!(file.try_lock_shared(), Err(TryLockError::WouldBlock)))
}

/// Waits until no service holds the socket's lock. The status of the
/// service that answers instead, when the holder was starting, not exiting.
async fn wait_for_exit(socket: &Path) -> Result<Option<Status>> {
    let deadline = Instant::now() + START_TIMEOUT;
    while socket_locked(socket) {
        if let Ok(Probe::Running(status)) = probe(socket).await {
            return Ok(Some(status));
        }
        if Instant::now() > deadline {
            return Err(Error::Protocol(format!(
                "a browser service holds {}.lock but does not answer; it may still be shutting down",
                socket.display()
            )));
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    Ok(None)
}

async fn wait_until_running(socket: &Path, state_dir: &Path) -> Result<Probe> {
    let deadline = Instant::now() + START_TIMEOUT;
    loop {
        // The owner token is written before the socket accepts connections.
        // Errors while the new daemon comes up are retried until the deadline.
        if let Ok(probe @ (Probe::Running(_) | Probe::Legacy)) = probe(socket).await {
            return Ok(probe);
        }
        if Instant::now() > deadline {
            return Err(Error::Protocol(format!(
                "started clast-browserd, but it did not answer on {} within {}s; see {} or `journalctl --user -u {}`",
                socket.display(),
                START_TIMEOUT.as_secs(),
                state_dir.join(LOG).display(),
                unit_name(state_dir),
            )));
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// Holds `<state dir>/start.lock` while it lives.
pub(crate) struct StartLock {
    _file: std::fs::File,
}

impl StartLock {
    pub(crate) async fn take(state_dir: &Path) -> Result<Self> {
        files::create_private_dir(state_dir).map_err(|e| file_error(state_dir, e))?;
        let path = state_dir.join("start.lock");
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .private()
            .open(&path)
            .map_err(|e| file_error(&path, e))?;
        let deadline = Instant::now() + START_TIMEOUT * 2;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Self { _file: file }),
                Err(TryLockError::WouldBlock) => {}
                Err(TryLockError::Error(e)) => return Err(file_error(&path, e)),
            }
            if Instant::now() > deadline {
                return Err(Error::Protocol(
                    "another client has been starting the browser service for too long".into(),
                ));
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }
}

/// The one binary that runs the service as `clast-browser serve` (#928).
const SERVICE: &str = "clast-browser";

/// The daemon's name before #928, kept for one release.
const LEGACY: &str = "clast-browserd";

/// `name`'s file: with `.exe` on Windows.
fn file_name(name: &str) -> String {
    format!("{name}{}", std::env::consts::EXE_SUFFIX)
}

fn is_service(exe: &Path) -> bool {
    exe.file_name().is_some_and(|n| {
        n == SERVICE || (cfg!(windows) && n.eq_ignore_ascii_case(file_name(SERVICE)))
    })
}

/// The daemon to start: `CLAST_BROWSERD`, else [`daemon_for`] this
/// executable.
pub(crate) fn daemon_path() -> PathBuf {
    if let Some(path) = std::env::var_os("CLAST_BROWSERD").filter(|p| !p.is_empty()) {
        return path.into();
    }
    daemon_for(
        std::env::current_exe().ok().as_deref(),
        std::env::var_os("PATH").as_deref(),
    )
}

/// This executable when it is `clast-browser`. Otherwise, as with the old
/// `clast-browser-mcp`, the `clast-browserd` installed beside it, then
/// `clast-browser` beside it, then `clast-browser` on `path`, then
/// `clast-browserd` there. Preferring the old daemon beside the client keeps
/// an install where only the MCP server was updated working: its sibling
/// `clast-browser` may predate `serve`.
fn daemon_for(exe: Option<&Path>, path: Option<&std::ffi::OsStr>) -> PathBuf {
    let candidates = exe.into_iter().flat_map(|exe| {
        if is_service(exe) {
            vec![exe.to_owned()]
        } else {
            vec![
                exe.with_file_name(file_name(LEGACY)),
                exe.with_file_name(file_name(SERVICE)),
            ]
        }
    });
    if let Some(found) = candidates.into_iter().find(|p| p.is_file()) {
        return found;
    }
    let on_path = |name: &str| {
        path.into_iter()
            .flat_map(std::env::split_paths)
            .any(|dir| dir.join(file_name(name)).is_file())
    };
    if !on_path(SERVICE) && on_path(LEGACY) {
        file_name(LEGACY).into()
    } else {
        file_name(SERVICE).into()
    }
}

/// Whether `exe` is the old daemon: an app can bundle either binary under a
/// longer name, such as `clast-browser-x86_64`.
fn is_legacy(exe: &Path) -> bool {
    let name = exe.file_name().unwrap_or_default().to_ascii_lowercase();
    let more = name.as_encoded_bytes().strip_prefix(LEGACY.as_bytes());
    // Not `clast-browserdev`.
    more.is_some_and(|more| !more.first().is_some_and(u8::is_ascii_alphanumeric))
}

/// The arguments before the daemon's flags: `serve`, whatever name
/// `clast-browser` has, but none for the old `clast-browserd`.
pub fn serve_args(daemon: &Path) -> &'static [&'static str] {
    if is_legacy(daemon) { &[] } else { &["serve"] }
}

/// The [`exe_build`] of the program `daemon` runs. A script's own file says
/// nothing about that: the npm package's stands beside its `clast-browser`,
/// and what another one runs is not known.
fn build_of(daemon: &Path) -> Option<String> {
    let is_script = |file: &Path| {
        let mut start = [0; 2];
        let read = std::fs::File::open(file).and_then(|mut file| file.read_exact(&mut start));
        read.is_ok() && &start == b"#!"
    };
    if !is_script(daemon) {
        return exe_build(daemon);
    }
    let script = std::fs::canonicalize(daemon).ok()?;
    let binary = script.with_file_name(file_name(SERVICE));
    exe_build(&binary).filter(|_| !is_script(&binary))
}

/// How to give the client a `clast-browser` it can start.
const FIX: &str = "install a current clast-browser (https://github.com/clast-dev/browser#readme), or name one with CLAST_BROWSERD or Endpoint::ensure_service_with";

/// `daemon` as an absolute path, once it is there and, unless it is the old
/// `clast-browserd` or this process, runs here and knows `serve`: it answers
/// `--version` with one, or with a usage that names `serve`.
pub(crate) async fn usable(daemon: &Path) -> Result<PathBuf> {
    let Some(exe) = resolve(daemon) else {
        let named = daemon.components().count() > 1;
        let place = if named { "" } else { " on PATH" };
        return Err(Error::Binary(format!(
            "there is no {}{place} to start the browser service from; {FIX}",
            daemon.display()
        )));
    };
    let exe = std::path::absolute(exe)?;
    match unusable(&exe).await {
        Some(why) => Err(Error::Binary(format!("{} {why}; {FIX}", exe.display()))),
        None => Ok(exe),
    }
}

/// Why the file `exe` cannot run the service, as [`usable`] tells.
pub(crate) async fn unusable(exe: &Path) -> Option<String> {
    if is_legacy(exe) || std::env::current_exe().is_ok_and(|own| own == exe) {
        return None;
    }
    let mut version = tokio::process::Command::new(exe);
    version
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let why = match tokio::time::timeout(START_TIMEOUT, version.output()).await {
        // It prints its build id alone, a version or a commit. Most other
        // programs say their name too.
        Ok(Ok(out)) if out.status.success() => {
            let said = String::from_utf8_lossy(&out.stdout);
            if said.split_whitespace().count() == 1 {
                return None;
            }
            "is not clast-browser".to_owned()
        }
        Ok(Ok(out)) => {
            let err = String::from_utf8_lossy(&out.stderr);
            // The old daemon's usage names `serve` too, which it does not take.
            let daemon = err.contains("unknown argument");
            match out.status.code() {
                Some(2) if err.contains("clast-browser serve") && !daemon => return None,
                Some(2) => "is too old to run the browser service".to_owned(),
                _ => {
                    let line = err.lines().next().unwrap_or_default();
                    format!("does not run here ({}): {line}", out.status)
                }
            }
        }
        Ok(Err(e)) => format!("does not run here: {e}"),
        Err(_) => format!(
            "did not answer --version within {}s",
            START_TIMEOUT.as_secs()
        ),
    };
    Some(why)
}

/// The service just started from `daemon` speaks no protocol of this client.
fn mismatched(daemon: &Path, status: &Status) -> Error {
    let fix = if status.protocol_min > NEWEST_PROTOCOL {
        "it is newer than this client: update the client, or name an older clast-browser with CLAST_BROWSERD or Endpoint::ensure_service_with"
    } else {
        FIX
    };
    Error::Binary(format!(
        "{} ({}, protocol {}-{}) does not match this client (protocol {PROTOCOL_VERSION}); {fix}",
        daemon.display(),
        status.build,
        status.protocol_min,
        status.protocol_max,
    ))
}

/// `daemon` as an existing file: itself when it names a path, else the
/// program the OS finds: on `PATH`, and on Windows first beside this
/// executable. Windows runs a program named without its `.exe`.
pub(crate) fn resolve(daemon: &Path) -> Option<PathBuf> {
    let file = |path: PathBuf| {
        let mut exe = path.clone().into_os_string();
        exe.push(std::env::consts::EXE_SUFFIX);
        [path, exe.into()].into_iter().find(|p| p.is_file())
    };
    if daemon.components().count() > 1 {
        return file(daemon.to_owned());
    }
    let beside = std::env::current_exe().ok().filter(|_| cfg!(windows));
    let beside = beside.and_then(|exe| exe.parent().map(Path::to_owned));
    let path = std::env::var_os("PATH").unwrap_or_default();
    beside
        .into_iter()
        .chain(std::env::split_paths(&path))
        .filter_map(|dir| file(dir.join(daemon)))
        .find(|exe| executable(exe))
}

#[cfg(unix)]
fn executable(file: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    file.metadata()
        .is_ok_and(|meta| meta.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn executable(_: &Path) -> bool {
    true
}

pub(crate) const LOG: &str = "service.log";

/// Unit (Linux) or launchd label suffix: one service per state dir.
pub(crate) fn unit_name(state_dir: &Path) -> String {
    // FNV-1a: stable across builds, unlike std's hasher.
    let hash = state_dir
        .as_os_str()
        .as_encoded_bytes()
        .iter()
        .fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
            (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3)
        });
    format!("clast-browser-{:08x}", hash as u32)
}

/// The variables the daemon reads, minus the clients' credentials. A child
/// inherits them; a service manager needs them named.
#[cfg(unix)]
pub(crate) fn daemon_env() -> Vec<(String, String)> {
    std::env::vars()
        .filter(|(k, _)| {
            (k.starts_with("CLAST_BROWSER_")
                && !matches!(
                    k.as_str(),
                    "CLAST_BROWSER_TOKEN"
                        | "CLAST_BROWSER_HOST_TOKEN"
                        | "CLAST_BROWSER_AGENT_LABEL"
                ))
                || matches!(k.as_str(), "XDG_CACHE_HOME" | "PORTLESS_ROUTES")
        })
        .collect()
}

fn launch(daemon: &Path, socket: &Path, state_dir: &Path) -> Result<()> {
    let mut args: Vec<&std::ffi::OsStr> = serve_args(daemon).iter().map(|a| a.as_ref()).collect();
    args.extend([
        "--socket".as_ref(),
        socket.as_os_str(),
        "--state-dir".as_ref(),
        state_dir.as_os_str(),
    ]);
    let path = state_dir.join(LOG);
    let mut log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .private()
        .open(&path)
        .map_err(|e| file_error(&path, e))?;
    match managed(daemon, &args, state_dir) {
        Ok(how) => {
            let line = format!("{STARTED} {} as {how}\n", daemon.display());
            std::io::Write::write_all(&mut log, line.as_bytes()).map_err(|e| file_error(&path, e))
        }
        Err(why) => detached(daemon, &args, (&path, log), &why),
    }
}

/// Starts each line the client logs when it starts the daemon.
const STARTED: &str = "clast-browser: started";

#[cfg(target_os = "linux")]
fn managed(
    daemon: &Path,
    args: &[&std::ffi::OsStr],
    state_dir: &Path,
) -> std::result::Result<&'static str, String> {
    let mut cmd = std::process::Command::new("systemd-run");
    cmd.args(["--user", "--quiet", "--collect", "--unit"])
        .arg(unit_name(state_dir));
    for (k, v) in daemon_env() {
        cmd.arg(format!("--setenv={k}={v}"));
    }
    cmd.arg("--").arg(daemon).args(args);
    run_quietly(cmd, "systemd-run --user")?;
    Ok("a systemd user unit")
}

#[cfg(target_os = "macos")]
fn managed(
    daemon: &Path,
    args: &[&std::ffi::OsStr],
    state_dir: &Path,
) -> std::result::Result<&'static str, String> {
    let label = format!("dev.clast.browser.{}", unit_name(state_dir));
    let domain = format!("gui/{}", unsafe { libc::getuid() });
    let log = state_dir.join(LOG);
    let mut argv = vec![daemon.as_os_str()];
    argv.extend_from_slice(args);
    let plist = launchd_plist(&label, &argv, &log, &daemon_env(), None);
    let path = state_dir.join("launchd.plist");
    std::fs::write(&path, plist).map_err(|e| format!("{}: {e}", path.display()))?;
    // A label stays loaded after its daemon exits; unload it first.
    let mut bootout = std::process::Command::new("launchctl");
    bootout.arg("bootout").arg(format!("{domain}/{label}"));
    let _ = run_quietly(bootout, "launchctl bootout");
    let mut bootstrap = std::process::Command::new("launchctl");
    bootstrap.arg("bootstrap").arg(&domain).arg(&path);
    run_quietly(bootstrap, "launchctl bootstrap")?;
    Ok("a launchd user agent")
}

/// With `socket`, `(name, path)`, launchd holds that socket and starts the
/// daemon on its first connection instead of at load (#933).
#[cfg(target_os = "macos")]
pub(crate) fn launchd_plist(
    label: &str,
    argv: &[&std::ffi::OsStr],
    log: &Path,
    env: &[(String, String)],
    socket: Option<(&str, &Path)>,
) -> String {
    fn esc(s: &str) -> String {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    }
    let string = |s: &str| format!("<string>{}</string>", esc(s));
    let args: String = argv.iter().map(|a| string(&a.to_string_lossy())).collect();
    let vars: String = env
        .iter()
        .map(|(k, v)| format!("<key>{}</key>{}", esc(k), string(v)))
        .collect();
    let log = string(&log.to_string_lossy());
    let (run_at_load, sockets) = match socket {
        // 0600: only this user may connect. launchd waits out a
        // 10 s throttle before starting a job that ran shorter; an idle
        // exit is no crash loop.
        Some((name, path)) => (
            "false",
            format!(
                "<key>Sockets</key><dict><key>{}</key><dict><key>SockPathName</key>{}<key>SockPathMode</key><integer>384</integer></dict></dict>\n<key>ThrottleInterval</key><integer>1</integer>\n",
                esc(name),
                string(&path.to_string_lossy()),
            ),
        ),
        None => ("true", String::new()),
    };
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>Label</key>{label}
<key>ProgramArguments</key><array>{args}</array>
<key>EnvironmentVariables</key><dict>{vars}</dict>
<key>RunAtLoad</key><{run_at_load}/>
<key>KeepAlive</key><false/>
{sockets}<key>StandardOutPath</key>{log}
<key>StandardErrorPath</key>{log}
</dict></plist>
"#,
        label = string(label),
    )
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn managed(
    _: &Path,
    _: &[&std::ffi::OsStr],
    _: &Path,
) -> std::result::Result<&'static str, String> {
    Err("no service manager on this OS".into())
}

/// Runs `cmd` to completion; its output is the error when it fails.
#[cfg(unix)]
pub(crate) fn run_quietly(
    mut cmd: std::process::Command,
    what: &str,
) -> std::result::Result<(), String> {
    let out = cmd
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| format!("{what}: {e}"))?;
    if out.status.success() {
        return Ok(());
    }
    let err = String::from_utf8_lossy(&out.stderr);
    Err(format!("{what}: {}: {}", out.status, err.trim()))
}

/// The fallback, and the only way on Windows: a child that leaves the
/// caller's terminal and process group, logging to `<state dir>/service.log`.
fn detached(
    daemon: &Path,
    args: &[&std::ffi::OsStr],
    (path, mut log): (&Path, std::fs::File),
    why: &str,
) -> Result<()> {
    use std::io::Write;
    let [how, end] = process::DETACHED;
    writeln!(
        log,
        "{STARTED} {} {how} ({why}), so it ends with {end}",
        daemon.display()
    )
    .map_err(|e| file_error(path, e))?;
    let mut cmd = std::process::Command::new(daemon);
    cmd.args(args)
        .stdin(std::process::Stdio::null())
        .stdout(log.try_clone().map_err(|e| file_error(path, e))?)
        .stderr(log);
    let mut child = process::spawn_detached(&mut cmd)
        .map_err(|e| Error::Protocol(format!("start {}: {e}", daemon.display())))?;
    // Reaps it whenever it exits, so it never lingers as a zombie.
    std::thread::spawn(move || child.wait());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(min: u32, max: u32, build: &str, sessions: &[&str]) -> Status {
        Status {
            protocol_min: min,
            protocol_max: max,
            build: build.into(),
            sessions: sessions.iter().map(|s| (*s).to_owned()).collect(),
        }
    }

    #[test]
    fn same_build_is_used() {
        let v = PROTOCOL_VERSION;
        assert_eq!(status(v, v, BUILD_ID, &[]).plan(Some("ours")), Plan::Use);
        assert_eq!(
            status(v, v, BUILD_ID, &["w1"]).plan(Some("ours")),
            Plan::Use
        );
    }

    #[test]
    fn another_build_without_sessions_is_restarted() {
        let v = PROTOCOL_VERSION;
        assert_eq!(status(v, v, "old", &[]).plan(Some("ours")), Plan::Restart);
        assert_eq!(
            status(v, NEWEST_PROTOCOL, "old", &[]).plan(Some("ours")),
            Plan::Restart
        );
        assert_eq!(
            status(v - 1, v - 1, "old", &[]).plan(Some("ours")),
            Plan::Restart
        );
    }

    #[test]
    fn sessions_keep_an_old_service_that_still_speaks_our_protocol() {
        let v = PROTOCOL_VERSION;
        assert_eq!(
            status(v - 1, v, "old", &["w1"]).plan(Some("ours")),
            Plan::Use
        );
    }

    #[test]
    fn sessions_keep_an_old_service_without_our_protocol_and_fail() {
        let v = PROTOCOL_VERSION;
        let plan = status(v - 1, v - 1, "old", &["w1", "w2"]).plan(Some("ours"));
        assert_eq!(plan, Plan::Outdated(vec!["w1".into(), "w2".into()]));
    }

    #[test]
    fn a_newer_service_is_never_replaced() {
        let v = PROTOCOL_VERSION;
        let next = NEWEST_PROTOCOL + 1;
        assert_eq!(status(v, next, "new", &[]).plan(Some("ours")), Plan::Use);
        assert!(matches!(
            status(next, next, "new", &["w1"]).plan(Some("ours")),
            Plan::Outdated(_)
        ));
        // By its build, where the protocol is the same.
        let (old, new) = ("0.1.0-alpha.1+aaa+9.10", "0.1.0-alpha.2+bbb+9.20");
        assert_eq!(status(v, v, new, &[]).plan(Some(old)), Plan::Use);
        assert_eq!(status(v, v, old, &[]).plan(Some(new)), Plan::Restart);
    }

    /// Daemons of one crate version tell their builds apart by executable.
    #[test]
    fn a_daemon_built_from_the_installed_file_is_used_and_another_is_replaced() {
        let v = PROTOCOL_VERSION;
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("clast-browserd");
        std::fs::write(&exe, "old").unwrap();
        let running = exe_build(&exe).unwrap();
        let same = status(v, v, &running, &[]);
        assert_eq!(same.plan(exe_build(&exe).as_deref()), Plan::Use);
        // An update replaces the file the running daemon was started from.
        std::fs::write(&exe, "newer build").unwrap();
        assert_eq!(same.plan(exe_build(&exe).as_deref()), Plan::Restart);
        // With no daemon to start, nothing replaces it.
        assert_eq!(same.plan(None), Plan::Use);
    }

    #[test]
    fn the_daemon_is_the_running_binary_else_its_siblings() {
        let dir = tempfile::tempdir().unwrap();
        let file = |name: &str| {
            let path = dir.path().join(file_name(name));
            std::fs::write(&path, "").unwrap();
            path
        };
        let cli = file(SERVICE);
        let mcp = dir.path().join("clast-browser-mcp");
        assert_eq!(daemon_for(Some(&cli), None), cli);
        assert_eq!(daemon_for(Some(&mcp), None), cli);
        // An install from before #928: the old MCP server's own daemon.
        let legacy = file(LEGACY);
        assert_eq!(daemon_for(Some(&mcp), None), legacy);
        assert_eq!(daemon_for(Some(&cli), None), cli);

        // Nothing beside the client: `clast-browser` on PATH, else the old
        // daemon there.
        let client = tempfile::tempdir().unwrap();
        let sdk_client = client.path().join("some-client");
        let old_only = tempfile::tempdir().unwrap();
        std::fs::write(old_only.path().join(file_name(LEGACY)), "").unwrap();
        let path = std::env::join_paths([old_only.path()]).unwrap();
        assert_eq!(
            daemon_for(Some(&sdk_client), Some(&path)),
            PathBuf::from(file_name(LEGACY))
        );
        let path = std::env::join_paths([old_only.path(), dir.path()]).unwrap();
        assert_eq!(
            daemon_for(Some(&sdk_client), Some(&path)),
            PathBuf::from(file_name(SERVICE))
        );
        assert_eq!(
            daemon_for(Some(&sdk_client), None),
            PathBuf::from(file_name(SERVICE))
        );
        assert_eq!(serve_args(&cli), ["serve"]);
        assert!(serve_args(&legacy).is_empty());
        for renamed in ["clast-browser-x86_64", "clast-browserdev", "browser"] {
            assert_eq!(serve_args(Path::new(renamed)), ["serve"], "{renamed}");
        }
        for old in ["CLAST-BROWSERD.EXE", "clast-browserd-x86_64"] {
            assert!(serve_args(Path::new(old)).is_empty(), "{old}");
        }
    }

    /// #722: the npm package has a script on `PATH`, newer than the binary
    /// beside it.
    #[test]
    fn a_script_has_the_build_of_the_binary_beside_it_or_none() {
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join(file_name(SERVICE));
        std::fs::write(&binary, "binary").unwrap();
        let script = dir.path().join("run.sh");
        std::fs::write(&script, "#!/bin/sh\n").unwrap();
        assert_eq!(build_of(&binary), exe_build(&binary));
        assert_eq!(build_of(&script), exe_build(&binary));
        assert!(build_of(&script).is_some());
        std::fs::write(&binary, "#!/bin/sh\n").unwrap();
        assert_eq!(build_of(&binary), None, "runs who knows what");
        std::fs::remove_file(&binary).unwrap();
        assert_eq!(build_of(&script), None);
    }

    /// An app that embeds the SDK has another build id than the installed
    /// `clast-browser` it starts.
    #[test]
    fn an_app_of_another_build_keeps_the_service_its_daemon_runs() {
        let v = PROTOCOL_VERSION;
        let running = status(v, v, "0.1.0-alpha.2+bbb+9.20", &[]);
        assert_eq!(running.plan(Some("0.3.0+9.20")), Plan::Use);
        assert_eq!(running.plan(Some("0.3.0+9.30")), Plan::Restart);
    }

    #[test]
    fn units_differ_by_state_dir() {
        let a = unit_name(Path::new("/a"));
        assert_eq!(a, unit_name(Path::new("/a")));
        assert_ne!(a, unit_name(Path::new("/b")));
        assert!(a.starts_with("clast-browser-"));
    }
}
