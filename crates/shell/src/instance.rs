//! One shell per service: a second launch for the same service socket hands
//! its request to the running shell and exits.
//!
//! For the service socket `browser.sock`, the first shell holds an exclusive
//! lock on `browser.shell.lock` for its lifetime and listens on
//! `browser.shell.sock` beside it. A later launch that finds the lock held
//! connects to that socket, writes its request as one line and waits for
//! `ok`. On Windows the path names a pipe instead ([`local`]). The lock, not
//! the socket file, decides who runs, so a socket left behind by a crashed
//! shell is replaced instead of answered.

use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use clast_browser_os::{files::create_private_dir, local};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};

/// How long a later launch waits for the running shell to listen and answer.
const HANDOFF_TIMEOUT: Duration = Duration::from_secs(3);
/// Longest request line accepted from a connecting launch: fits a `host`
/// request's 64-character token and 32-digit store.
const MAX_LINE: usize = 128;

/// What a launch, or the service, asks of the shell.
#[derive(Clone, PartialEq, Eq)]
pub enum Request {
    /// Show a browser window, and bring the app forward when `activate`.
    Open { activate: bool },
    /// Open a window an agent can join, shown as `view.agent_open` says.
    /// Only the service sends it.
    OpenForAgent,
    /// Run without a window, from the menu bar.
    Background,
    /// Host the WebKit workspace whose host token is `token`, with no
    /// window the person sees, its site data in the persistent WebKit
    /// store `store` (32 hex digits) when given. Only the service sends it.
    Host {
        token: String,
        store: Option<String>,
    },
    /// Delete persistent WebKit store `store`: its workspace ended while
    /// no host of it was attached. Only the service sends it, and hears
    /// `gone` once the app reported through `removal` that the store is.
    Forget { store: String, removal: Removal },
}

/// How long the service waits for the app to remove a store before it
/// hears `kept` and leaves the store for the next app.
const REMOVE_WITHIN: Duration = Duration::from_secs(20);

/// Where the app reports whether a [`Request::Forget`] removed its store.
/// Equal to every other: it is no part of what was asked.
#[derive(Clone, Default)]
pub struct Removal(Arc<Mutex<Option<oneshot::Sender<bool>>>>);

impl Removal {
    fn new() -> (Self, oneshot::Receiver<bool>) {
        let (sender, receiver) = oneshot::channel();
        (Self(Arc::new(Mutex::new(Some(sender)))), receiver)
    }

    /// The store is gone, or the app could not remove it.
    pub fn done(&self, removed: bool) {
        let sender = self.0.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(sender) = sender {
            let _ = sender.send(removed);
        }
    }
}

impl PartialEq for Removal {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for Removal {}

impl std::fmt::Debug for Request {
    /// Never shows a host token.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Request::Open { activate } => {
                f.debug_struct("Open").field("activate", activate).finish()
            }
            Request::OpenForAgent => f.write_str("OpenForAgent"),
            Request::Background => f.write_str("Background"),
            Request::Host { .. } => f.write_str("Host"),
            Request::Forget { .. } => f.write_str("Forget"),
        }
    }
}

impl Request {
    /// The request for a launch with these command-line arguments.
    /// `--engine-host`, which the service starts the app with, runs it
    /// windowless like `--background`.
    pub fn from_args<I: IntoIterator<Item = A>, A: AsRef<std::ffi::OsStr>>(args: I) -> Self {
        let (mut activate, mut background) = (false, false);
        for arg in args {
            match arg.as_ref().to_str() {
                Some("--activate") => activate = true,
                Some("--background" | "--engine-host") => background = true,
                _ => {}
            }
        }
        if background && !activate {
            Request::Background
        } else {
            Request::Open { activate }
        }
    }

    /// The request when the shell runs as the app bundle's executable
    /// (`bundled`): opening the app from Finder, the Dock or `open` brings
    /// it forward, as the person asked for it. The binary run from `target`
    /// keeps its arguments' request, and `--background` or `--engine-host`
    /// never comes forward.
    pub fn in_app(self, bundled: bool) -> Self {
        match self {
            Request::Open { activate: false } if bundled => Request::Open { activate: true },
            request => request,
        }
    }

    fn line(&self) -> String {
        match self {
            Request::Open { activate: false } => "open window".into(),
            Request::Open { activate: true } => "open activate".into(),
            // The line every version of the service sends.
            Request::OpenForAgent => "open".into(),
            Request::Background => "background".into(),
            Request::Host { token, store: None } => format!("host {token}"),
            Request::Host {
                token,
                store: Some(store),
            } => format!("host {token} {store}"),
            Request::Forget { store, .. } => format!("forget {store}"),
        }
    }

    fn parse(line: &str) -> Option<Self> {
        let word = |w: &str| !w.is_empty() && w.bytes().all(|b| b.is_ascii_alphanumeric());
        let store = |s: &str| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit());
        match line.trim_end() {
            "open window" => Some(Request::Open { activate: false }),
            "open activate" => Some(Request::Open { activate: true }),
            "open" => Some(Request::OpenForAgent),
            "background" => Some(Request::Background),
            line => {
                if let Some(s) = line.strip_prefix("forget ") {
                    return store(s).then(|| Request::Forget {
                        store: s.to_owned(),
                        removal: Removal::default(),
                    });
                }
                let mut words = line.strip_prefix("host ")?.split(' ');
                let token = words.next().filter(|t| word(t))?;
                let s = match words.next() {
                    None => None,
                    Some(s) if store(s) => Some(s.to_owned()),
                    Some(_) => return None,
                };
                words.next().is_none().then(|| Request::Host {
                    token: token.to_owned(),
                    store: s,
                })
            }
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
    socket: PathBuf,
    _lock: File,
}

impl Instance {
    /// Listens for later launches and forwards each one's request to the
    /// returned receiver. Must be called inside a Tokio runtime.
    pub fn serve(self) -> std::io::Result<mpsc::UnboundedReceiver<Request>> {
        let listener = local::listen(&self.socket)?;
        let (requests, received) = mpsc::unbounded_channel();
        let lock = Arc::new(self._lock);
        tokio::spawn(async move {
            // The lock goes last. The next shell takes it and listens at
            // once, which fails on Windows while any pipe is open here.
            let lock = lock;
            let listener = listener;
            while !requests.is_closed() {
                let Ok((stream, _)) = listener.accept().await else {
                    // Out of descriptors or an aborted connection: keep the
                    // lock, so no second shell starts, and try again.
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                };
                let requests = requests.clone();
                let lock = lock.clone();
                tokio::spawn(async move {
                    let _lock = lock;
                    let within = HANDOFF_TIMEOUT + REMOVE_WITHIN;
                    let _ = tokio::time::timeout(within, answer(stream, &requests)).await;
                });
            }
        });
        Ok(received)
    }
}

async fn answer(
    stream: impl AsyncRead + AsyncWrite,
    requests: &mpsc::UnboundedSender<Request>,
) -> std::io::Result<()> {
    let (read, mut write) = tokio::io::split(stream);
    let mut line = String::new();
    tokio::io::AsyncReadExt::take(tokio::io::BufReader::new(read), MAX_LINE as u64)
        .read_line(&mut line)
        .await?;
    // A line cut off at the limit is no request, even if a prefix parses.
    let whole = line.ends_with('\n');
    let request = Request::parse(&line).filter(|_| whole);
    let reply = match request {
        // Answered once the store is gone, so the service lists it until then.
        Some(Request::Forget { store, .. }) => {
            let (removal, removed) = Removal::new();
            match requests.send(Request::Forget { store, removal }) {
                Ok(()) => match tokio::time::timeout(REMOVE_WITHIN, removed).await {
                    Ok(Ok(true)) => "gone\n",
                    _ => "kept\n",
                },
                Err(_) => "closing\n",
            }
        }
        Some(request) => match requests.send(request) {
            Ok(()) => "ok\n",
            Err(_) => "closing\n",
        },
        None => "unknown request\n",
    };
    write.write_all(reply.as_bytes()).await?;
    write.flush().await
}

/// Becomes the shell for the service on `service_socket`, or hands `request`
/// to the shell already running for it. Blocks, so never call it from a
/// Tokio task.
pub fn claim(service_socket: &Path, request: Request) -> Result<Claim, InstanceError> {
    let io = |path: &Path| {
        let path = path.to_path_buf();
        move |source| InstanceError::Io { path, source }
    };
    if let Some(dir) = service_socket.parent() {
        // As private as the service makes it, which may start later.
        create_private_dir(dir).map_err(io(dir))?;
    }
    let lock_path = service_socket.with_extension("shell.lock");
    let socket = service_socket.with_extension("shell.sock");
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .map_err(io(&lock_path))?;
    // Retry both ways while the holder is starting to listen or exiting:
    // a lock released mid-wait (the shell quit, or a child forked elsewhere
    // briefly shared its descriptor) makes this launch the shell.
    let deadline = Instant::now() + HANDOFF_TIMEOUT;
    loop {
        match lock.try_lock() {
            Ok(()) => break,
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(error)) => return Err(io(&lock_path)(error)),
        }
        if send(&socket, &request).is_ok_and(|reply| reply == "ok") {
            return Ok(Claim::Handed);
        }
        if Instant::now() >= deadline {
            return Err(InstanceError::NoAnswer(socket));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(Claim::First(Instance {
        socket,
        _lock: lock,
    }))
}

fn send(socket: &Path, request: &Request) -> std::io::Result<String> {
    let exchange = async {
        let mut stream = local::Stream::connect(socket).await?;
        stream
            .write_all(format!("{}\n", request.line()).as_bytes())
            .await?;
        let mut reply = String::new();
        tokio::io::BufReader::new(stream)
            .read_line(&mut reply)
            .await?;
        Ok(reply.trim_end().to_owned())
    };
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async { tokio::time::timeout(HANDOFF_TIMEOUT, exchange).await? })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opening_the_app_brings_it_forward() {
        let plain = Request::Open { activate: false };
        assert_eq!(plain.clone().in_app(true), Request::Open { activate: true });
        assert_eq!(plain.clone().in_app(false), plain);
        // Start at login stays in the menu bar, and the service's windowless
        // engine host never comes forward.
        assert_eq!(Request::Background.in_app(true), Request::Background);
        assert_eq!(
            Request::from_args(["--engine-host"]).in_app(true),
            Request::Background
        );
    }

    #[test]
    fn arguments_pick_the_request() {
        assert_eq!(Request::from_args(["--background"]), Request::Background);
        assert_eq!(Request::from_args(["--engine-host"]), Request::Background);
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
            Request::OpenForAgent,
            Request::Background,
            Request::Host {
                token: "ab".repeat(32),
                store: None,
            },
            Request::Host {
                token: "ab".repeat(32),
                store: Some("0f".repeat(16)),
            },
            Request::Forget {
                store: "0f".repeat(16),
                removal: Removal::default(),
            },
        ] {
            let line = format!("{}\n", request.line());
            assert!(line.len() <= MAX_LINE, "{} bytes", line.len());
            assert_eq!(Request::parse(&line), Some(request));
        }
        // What the service sends for an agent.
        assert_eq!(Request::parse("open\n"), Some(Request::OpenForAgent));
        assert_eq!(Request::parse("quit\n"), None);
        assert_eq!(Request::parse("host \n"), None);
        assert_eq!(Request::parse("host a b\n"), None);
        let store = "0f".repeat(16);
        assert_eq!(Request::parse(&format!("host a {store} c\n")), None);
        assert_eq!(Request::parse("forget 0f\n"), None);
        assert_eq!(Request::parse(&format!("forget {store}x\n")), None);
    }

    #[test]
    fn a_host_request_never_shows_its_token() {
        let request = Request::Host {
            token: "secret0".into(),
            store: Some("5ec2e7".repeat(5) + "00"),
        };
        assert!(!format!("{request:?}").contains("5ec2e7"));
        assert!(!format!("{request:?}").contains("secret0"));
    }

    /// #255: the service hears `gone` only once the app removed the store,
    /// and `kept` when it could not.
    #[tokio::test]
    async fn forget_is_answered_once_the_store_is_removed() {
        use tokio::io::AsyncReadExt as _;
        for (removed, expected) in [(true, "gone\n"), (false, "kept\n")] {
            let (mut service, shell) = tokio::io::duplex(1024);
            let (requests, mut received) = mpsc::unbounded_channel();
            let store = "0f".repeat(16);
            service
                .write_all(format!("forget {store}\n").as_bytes())
                .await
                .unwrap();
            let answering = tokio::spawn(async move { answer(shell, &requests).await });
            let Some(Request::Forget { store: s, removal }) = received.recv().await else {
                panic!("a forget request");
            };
            assert_eq!(s, store);
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert!(!answering.is_finished(), "answered before the removal");
            removal.done(removed);
            answering.await.unwrap().unwrap();
            let mut reply = String::new();
            service.read_to_string(&mut reply).await.unwrap();
            assert_eq!(reply, expected);
        }
    }

    #[tokio::test]
    async fn a_line_cut_off_at_the_limit_is_refused() {
        use tokio::io::AsyncReadExt as _;
        let (mut launch, shell) = tokio::io::duplex(1024);
        let (requests, mut received) = mpsc::unbounded_channel();
        // Its first MAX_LINE bytes alone would parse as a host request.
        let line = format!("host {}\n", "a".repeat(2 * MAX_LINE));
        launch.write_all(line.as_bytes()).await.unwrap();
        answer(shell, &requests).await.unwrap();
        let mut reply = String::new();
        launch.read_to_string(&mut reply).await.unwrap();
        assert_eq!(reply, "unknown request\n");
        assert!(received.try_recv().is_err(), "nothing was dispatched");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_second_launch_hands_its_request_to_the_first() {
        let dir = tempfile::tempdir().unwrap();
        let service = dir.path().join("browser.sock");
        let Claim::First(first) = claim(&service, Request::Background).unwrap() else {
            panic!("the first launch runs the shell");
        };
        let mut requests = first.serve().unwrap();

        let second =
            tokio::task::spawn_blocking(move || claim(&service, Request::Open { activate: true }));
        assert!(matches!(second.await.unwrap().unwrap(), Claim::Handed));
        assert_eq!(
            requests.recv().await,
            Some(Request::Open { activate: true })
        );
    }

    #[test]
    fn each_service_gets_its_own_shell() {
        let dir = tempfile::tempdir().unwrap();
        let first = claim(&dir.path().join("browser.sock"), Request::Background).unwrap();
        assert!(matches!(first, Claim::First(_)));
        assert!(matches!(
            claim(&dir.path().join("other.sock"), Request::Background).unwrap(),
            Claim::First(_)
        ));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_socket_left_by_a_crashed_shell_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let service = dir.path().join("browser.sock");
        // A bound socket nobody accepts on, with no lock held.
        drop(local::Listener::bind(dir.path().join("browser.shell.sock")).unwrap());
        let Claim::First(first) = claim(&service, Request::Background).unwrap() else {
            panic!("no shell runs");
        };
        first.serve().unwrap();
    }

    #[test]
    fn a_launch_that_finds_the_lock_held_takes_over_once_it_frees() {
        let dir = tempfile::tempdir().unwrap();
        let service = dir.path().join("browser.sock");
        // Another holder of the lock that never listens, then lets go.
        let held = File::create(dir.path().join("browser.shell.lock")).unwrap();
        held.lock().unwrap();
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            drop(held);
        });
        assert!(matches!(
            claim(&service, Request::Background).unwrap(),
            Claim::First(_)
        ));
        release.join().unwrap();
    }

    #[test]
    fn the_next_launch_takes_over_once_the_shell_exits() {
        let dir = tempfile::tempdir().unwrap();
        let service = dir.path().join("browser.sock");
        drop(claim(&service, Request::Background).unwrap());
        assert!(matches!(
            claim(&service, Request::Background).unwrap(),
            Claim::First(_)
        ));
    }
}
