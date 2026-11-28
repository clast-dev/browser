//! One shell per state directory: a second launch hands its request to the
//! running shell and exits.
//!
//! The first shell holds an exclusive lock on `shell.lock` for its lifetime
//! and listens on `shell.sock` beside it. A later launch that finds the lock
//! held connects to that socket, writes its request as one line and waits
//! for `ok`. The lock, not the socket file, decides who runs, so a socket
//! left behind by a crashed shell is replaced instead of answered.

use std::fs::{File, OpenOptions, TryLockError};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
use tokio::sync::mpsc;

const LOCK: &str = "shell.lock";
const SOCKET: &str = "shell.sock";
/// How long a later launch waits for the running shell to listen and answer.
const HANDOFF_TIMEOUT: Duration = Duration::from_secs(3);
/// Longest request line accepted from a connecting launch.
const MAX_LINE: usize = 64;

/// What a launch asks of the shell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Request {
    /// Show a browser window, and bring the app forward when `activate`.
    Open { activate: bool },
    /// Run without a window, from the menu bar.
    Background,
}

impl Request {
    /// The request for a launch with these command-line arguments.
    pub fn from_args<I: IntoIterator<Item = A>, A: AsRef<std::ffi::OsStr>>(args: I) -> Self {
        let (mut activate, mut background) = (false, false);
        for arg in args {
            match arg.as_ref().to_str() {
                Some("--activate") => activate = true,
                Some("--background") => background = true,
                _ => {}
            }
        }
        if background && !activate {
            Request::Background
        } else {
            Request::Open { activate }
        }
    }

    fn line(self) -> &'static str {
        match self {
            Request::Open { activate: false } => "open",
            Request::Open { activate: true } => "open activate",
            Request::Background => "background",
        }
    }

    fn parse(line: &str) -> Option<Self> {
        match line.trim_end() {
            "open" => Some(Request::Open { activate: false }),
            "open activate" => Some(Request::Open { activate: true }),
            "background" => Some(Request::Background),
            _ => None,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum InstanceError {
    #[error("could not use {}: {source}", .path.display())]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("the running shell did not answer on {} within {} s", .0.display(), HANDOFF_TIMEOUT.as_secs())]
    NoAnswer(PathBuf),
}

/// The outcome of [`claim`].
#[derive(Debug)]
pub enum Claim {
    /// This process is the shell for the directory. Keep it alive as long as
    /// the shell runs; dropping it lets the next launch take over.
    First(Instance),
    /// The running shell took the request; this launch should exit.
    Handed,
}

/// The running shell's hold on its directory.
#[derive(Debug)]
pub struct Instance {
    listener: UnixListener,
    _lock: File,
}

impl Instance {
    /// Forwards each later launch's request to the returned receiver. Must be
    /// called inside a Tokio runtime.
    pub fn serve(self) -> std::io::Result<mpsc::UnboundedReceiver<Request>> {
        self.listener.set_nonblocking(true)?;
        let listener = tokio::net::UnixListener::from_std(self.listener)?;
        let (requests, received) = mpsc::unbounded_channel();
        let lock = self._lock;
        tokio::spawn(async move {
            let _lock = lock;
            while let Ok((stream, _)) = listener.accept().await {
                if requests.is_closed() {
                    break;
                }
                let requests = requests.clone();
                tokio::spawn(async move {
                    let _ = tokio::time::timeout(HANDOFF_TIMEOUT, answer(stream, &requests)).await;
                });
            }
        });
        Ok(received)
    }
}

async fn answer(
    stream: tokio::net::UnixStream,
    requests: &mpsc::UnboundedSender<Request>,
) -> std::io::Result<()> {
    let (read, mut write) = stream.into_split();
    let mut line = String::new();
    tokio::io::AsyncReadExt::take(tokio::io::BufReader::new(read), MAX_LINE as u64)
        .read_line(&mut line)
        .await?;
    let reply = match Request::parse(&line) {
        Some(request) if requests.send(request).is_ok() => "ok\n",
        Some(_) => "closing\n",
        None => "unknown request\n",
    };
    write.write_all(reply.as_bytes()).await
}

/// Becomes the shell for `dir`, or hands `request` to the shell already
/// running there.
pub fn claim(dir: &Path, request: Request) -> Result<Claim, InstanceError> {
    let io = |path: &Path| {
        let path = path.to_path_buf();
        move |source| InstanceError::Io { path, source }
    };
    std::fs::create_dir_all(dir).map_err(io(dir))?;
    let lock_path = dir.join(LOCK);
    let socket = dir.join(SOCKET);
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .map_err(io(&lock_path))?;
    match lock.try_lock() {
        Ok(()) => {
            match std::fs::remove_file(&socket) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                    return Err(io(&socket)(error));
                }
                _ => {}
            }
            let listener = UnixListener::bind(&socket).map_err(io(&socket))?;
            Ok(Claim::First(Instance {
                listener,
                _lock: lock,
            }))
        }
        Err(TryLockError::WouldBlock) => {
            hand_off(&socket, request)?;
            Ok(Claim::Handed)
        }
        Err(TryLockError::Error(error)) => Err(io(&lock_path)(error)),
    }
}

/// Sends `request` to the shell listening on `socket`, retrying while it is
/// still starting to listen.
fn hand_off(socket: &Path, request: Request) -> Result<(), InstanceError> {
    let deadline = Instant::now() + HANDOFF_TIMEOUT;
    loop {
        if send(socket, request).is_ok_and(|reply| reply == "ok") {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(InstanceError::NoAnswer(socket.to_path_buf()));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn send(socket: &Path, request: Request) -> std::io::Result<String> {
    let mut stream = UnixStream::connect(socket)?;
    stream.set_read_timeout(Some(HANDOFF_TIMEOUT))?;
    writeln!(stream, "{}", request.line())?;
    let mut reply = String::new();
    BufReader::new(stream).read_line(&mut reply)?;
    Ok(reply.trim_end().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_pick_the_request() {
        assert_eq!(Request::from_args(["--background"]), Request::Background);
        assert_eq!(
            Request::from_args(Vec::<&str>::new()),
            Request::Open { activate: false }
        );
        assert_eq!(
            Request::from_args(["--activate"]),
            Request::Open { activate: true }
        );
        // Asking for focus outranks staying in the background.
        assert_eq!(
            Request::from_args(["--background", "--activate"]),
            Request::Open { activate: true }
        );
    }

    #[test]
    fn requests_survive_the_wire() {
        for request in [
            Request::Open { activate: false },
            Request::Open { activate: true },
            Request::Background,
        ] {
            assert_eq!(
                Request::parse(&format!("{}\n", request.line())),
                Some(request)
            );
        }
        assert_eq!(Request::parse("quit\n"), None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_second_launch_hands_its_request_to_the_first() {
        let dir = tempfile::tempdir().unwrap();
        let Claim::First(first) = claim(dir.path(), Request::Background).unwrap() else {
            panic!("the first launch runs the shell");
        };
        let mut requests = first.serve().unwrap();

        let path = dir.path().to_path_buf();
        let second =
            tokio::task::spawn_blocking(move || claim(&path, Request::Open { activate: true }));
        assert!(matches!(second.await.unwrap().unwrap(), Claim::Handed));
        assert_eq!(
            requests.recv().await,
            Some(Request::Open { activate: true })
        );
    }

    #[test]
    fn a_socket_left_by_a_crashed_shell_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        // A bound socket nobody accepts on, with no lock held.
        drop(UnixListener::bind(dir.path().join(SOCKET)).unwrap());
        assert!(matches!(
            claim(dir.path(), Request::Background).unwrap(),
            Claim::First(_)
        ));
    }

    #[test]
    fn the_next_launch_takes_over_once_the_shell_exits() {
        let dir = tempfile::tempdir().unwrap();
        let first = claim(dir.path(), Request::Background).unwrap();
        drop(first);
        assert!(matches!(
            claim(dir.path(), Request::Background).unwrap(),
            Claim::First(_)
        ));
    }
}
