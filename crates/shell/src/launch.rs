//! Starts `clast-browser serve` when no service answers on the endpoint's
//! socket.
//!
//! The started daemon is a separate process in its own process group, so it
//! keeps serving agents after the shell quits and a terminal's Ctrl+C does
//! not reach it. Its own idle exit and its one-daemon-per-state-directory
//! lock apply unchanged: when two shells start at once, the daemon that loses
//! the lock exits and both shells attach to the winner. Only the shell whose
//! child serves the socket, by its peer credentials, reports it as started.

use std::ffi::OsStr;
use std::fs::{DirBuilder, OpenOptions};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::time::Duration;

use clast_browser_sdk::{Client, Endpoint, Error};
use tokio::net::UnixStream;
use tokio::time::{Instant, sleep, timeout};

const DAEMON: &str = "clast-browser";
/// The first start downloads Chromium, which can take minutes.
const START_TIMEOUT: Duration = Duration::from_secs(300);
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// Whether a service was already answering or this call started one.
#[derive(Debug, PartialEq, Eq)]
pub enum Service {
    Running,
    /// This call started the daemon with this process id.
    Started(u32),
}

#[derive(Debug, thiserror::Error)]
pub enum LaunchError {
    #[error("{DAEMON} was not found in {} or on PATH ({path})", .dir.display())]
    NotFound { dir: PathBuf, path: String },
    #[error("no state directory to start {DAEMON} with; set CLAST_BROWSER_STATE_DIR or HOME")]
    NoStateDir,
    #[error("could not start {DAEMON}: {0}")]
    Spawn(#[from] std::io::Error),
    #[error("{DAEMON} exited ({status}); see {}", .log.display())]
    Exited { status: ExitStatus, log: PathBuf },
    #[error("{DAEMON} did not answer on {} within {} s; see {}", .socket.display(), START_TIMEOUT.as_secs(), .log.display())]
    Timeout { socket: PathBuf, log: PathBuf },
}

/// `clast-browser` next to `exe`, else the first one on `path`.
pub fn find_daemon(exe: &Path, path: Option<&OsStr>) -> Result<PathBuf, LaunchError> {
    let dir = exe.parent().unwrap_or(Path::new("")).to_path_buf();
    std::iter::once(dir.clone())
        .chain(path.map(std::env::split_paths).into_iter().flatten())
        .map(|dir| dir.join(DAEMON))
        .find(|candidate| {
            candidate
                .metadata()
                .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        })
        .ok_or_else(|| LaunchError::NotFound {
            dir,
            path: path.map_or_else(|| "unset".into(), |p| p.to_string_lossy().into_owned()),
        })
}

/// [`find_daemon`] for this process's executable and `PATH`.
pub fn daemon_next_to_shell() -> Result<PathBuf, LaunchError> {
    find_daemon(
        &std::env::current_exe()?,
        std::env::var_os("PATH").as_deref(),
    )
}

/// Attach to the service on `endpoint`, starting `daemon()` on its socket
/// and state directory when nothing answers there yet.
pub async fn ensure_service(
    endpoint: &Endpoint,
    daemon: impl FnOnce() -> Result<PathBuf, LaunchError>,
) -> Result<Service, LaunchError> {
    if answers(&endpoint.socket).await {
        return Ok(Service::Running);
    }
    let state_dir = endpoint
        .state_dir
        .as_deref()
        .ok_or(LaunchError::NoStateDir)?;
    let daemon = daemon()?;
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(state_dir)?;
    let log_path = state_dir.join("browserd.log");
    let deadline = Instant::now() + START_TIMEOUT;
    // A service that exits closes its socket first and holds its locks until
    // its browsers are closed; a daemon started before that exits at once.
    while clast_browser_sdk::socket_locked(&endpoint.socket) {
        if answers(&endpoint.socket).await {
            return Ok(Service::Running);
        }
        if Instant::now() >= deadline {
            return Err(LaunchError::Timeout {
                socket: endpoint.socket.clone(),
                log: log_path,
            });
        }
        sleep(Duration::from_millis(50)).await;
    }
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(&log_path)?;
    let mut child = Command::new(&daemon)
        .args(clast_browser_sdk::serve_args(&daemon))
        .arg("--socket")
        .arg(&endpoint.socket)
        .arg("--state-dir")
        .arg(state_dir)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        .process_group(0)
        .spawn()?;
    let mut exited = false;
    let result = loop {
        if !exited {
            match child.try_wait() {
                Err(error) => break Err(error.into()),
                Ok(Some(status)) => {
                    // A daemon starting on this socket won the lock race:
                    // wait for it. Any other exit, including a daemon on
                    // another socket holding the state directory, fails.
                    if !socket_lock_held(&endpoint.socket).await {
                        break Err(LaunchError::Exited {
                            status,
                            log: log_path,
                        });
                    }
                    exited = true;
                }
                Ok(None) => {}
            }
        }
        if answers(&endpoint.socket).await {
            let ours = !exited && peer_pid(&endpoint.socket).await == Some(child.id());
            break Ok(if ours {
                Service::Started(child.id())
            } else {
                Service::Running
            });
        }
        if Instant::now() >= deadline {
            break Err(LaunchError::Timeout {
                socket: endpoint.socket.clone(),
                log: log_path,
            });
        }
        sleep(Duration::from_millis(50)).await;
    };
    if !exited {
        // Reap the daemon if it exits while the shell is still open.
        std::thread::spawn(move || child.wait());
    }
    result
}

/// Whether a service completes the hello handshake on `socket`. A refused
/// token still proves a live service.
async fn answers(socket: &Path) -> bool {
    matches!(
        timeout(PROBE_TIMEOUT, Client::connect(socket, "")).await,
        Ok(Ok(_) | Err(Error::Rejected(_)))
    )
}

/// The process serving `socket`, from the connection's peer credentials.
async fn peer_pid(socket: &Path) -> Option<u32> {
    let stream = UnixStream::connect(socket).await.ok()?;
    let pid = stream.peer_cred().ok()?.pid()?;
    u32::try_from(pid).ok()
}

/// Whether another daemon holds `<socket>.lock`. A daemon takes the state
/// directory's lock just before the socket's, so allow it a moment.
async fn socket_lock_held(socket: &Path) -> bool {
    for _ in 0..20 {
        if clast_browser_sdk::socket_locked(socket) {
            return true;
        }
        sleep(Duration::from_millis(50)).await;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_daemon_next_to_the_shell_before_path() {
        let shell = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        for dir in [shell.path(), other.path()] {
            write_daemon(dir, 0o755);
        }
        let path = std::env::join_paths([other.path()]).unwrap();
        assert_eq!(
            find_daemon(&shell.path().join("clast-browser-shell"), Some(&path)).unwrap(),
            shell.path().join(DAEMON)
        );
        let elsewhere = tempfile::tempdir().unwrap();
        assert_eq!(
            find_daemon(&elsewhere.path().join("clast-browser-shell"), Some(&path)).unwrap(),
            other.path().join(DAEMON)
        );
    }

    #[test]
    fn a_non_executable_file_does_not_mask_the_daemon() {
        let shell = tempfile::tempdir().unwrap();
        let early = tempfile::tempdir().unwrap();
        let late = tempfile::tempdir().unwrap();
        write_daemon(shell.path(), 0o644);
        write_daemon(early.path(), 0o644);
        write_daemon(late.path(), 0o755);
        let path = std::env::join_paths([early.path(), late.path()]).unwrap();
        assert_eq!(
            find_daemon(&shell.path().join("clast-browser-shell"), Some(&path)).unwrap(),
            late.path().join(DAEMON)
        );
    }

    fn write_daemon(dir: &Path, mode: u32) {
        let daemon = dir.join(DAEMON);
        std::fs::write(&daemon, "").unwrap();
        std::fs::set_permissions(&daemon, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn a_missing_daemon_names_where_it_looked() {
        let shell = tempfile::tempdir().unwrap();
        let path = std::env::join_paths(["/nowhere/a", "/nowhere/b"]).unwrap();
        let message = find_daemon(&shell.path().join("clast-browser-shell"), Some(&path))
            .unwrap_err()
            .to_string();
        assert!(
            message.contains(&shell.path().display().to_string()),
            "{message}"
        );
        assert!(message.contains("/nowhere/a:/nowhere/b"), "{message}");
    }
}
