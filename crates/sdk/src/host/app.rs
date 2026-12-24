//! What the service asks of the app that is the visible browser, and the
//! listener that takes it.

use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::path::Path;
use std::str::FromStr;
use std::time::Duration;

pub use clast_browser_protocol::BrowserApp;

use clast_browser_os::files::{Private as _, create_private_dir};
use clast_browser_os::local;
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::sync::mpsc;

use crate::Result;

/// How long a connection gets to send its request.
const READ_WITHIN: Duration = Duration::from_secs(3);
/// Longest request line: fits a `host` request's 64-character token and
/// 32-digit store.
const MAX_LINE: u64 = 128;

/// One request of the service.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum AppRequest {
    /// Show a window an agent can ask to join, without taking the focus:
    /// host a workspace and make it joinable
    /// ([`Browser::set_joinable`](crate::Browser::set_joinable)).
    Open,
    /// Host the WebKit workspace whose host token is `token`, out of sight:
    /// [`Host::connect`](super::Host::connect) with it within 60 seconds.
    Host {
        token: String,
        /// The persistent store for its site data, 32 hex digits. The same
        /// store comes again when the workspace is handed over again, for
        /// example after the app quit.
        store: Option<String>,
    },
    /// Delete the site data in `store`: its workspace ended. Accept this
    /// once the data is gone, within 20 seconds.
    Forget { store: String },
}

impl std::fmt::Debug for AppRequest {
    /// Never shows a host token.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            AppRequest::Open => "Open",
            AppRequest::Host { .. } => "Host",
            AppRequest::Forget { .. } => "Forget",
        })
    }
}

/// The line is no request this version knows.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
#[error("unknown request")]
pub struct UnknownRequest;

impl FromStr for AppRequest {
    type Err = UnknownRequest;

    /// Reads a request line, without its newline.
    fn from_str(line: &str) -> std::result::Result<Self, UnknownRequest> {
        let token = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric());
        let store = |s: &str| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit());
        let words: Vec<_> = line.split(' ').collect();
        match words[..] {
            ["open"] => Ok(AppRequest::Open),
            ["host", t] if token(t) => Ok(AppRequest::Host {
                token: t.to_owned(),
                store: None,
            }),
            ["host", t, s] if token(t) && store(s) => Ok(AppRequest::Host {
                token: t.to_owned(),
                store: Some(s.to_owned()),
            }),
            ["forget", s] if store(s) => Ok(AppRequest::Forget {
                store: s.to_owned(),
            }),
            _ => Err(UnknownRequest),
        }
    }
}

/// Takes the service's requests on the socket named in the app's
/// [`BrowserApp`]. Dropping it stops listening.
pub struct AppListener {
    calls: mpsc::UnboundedReceiver<AppCall>,
    accepting: tokio::task::JoinHandle<()>,
    /// Locked while this copy of the app listens.
    _one: File,
}

impl AppListener {
    /// Listens on `socket`, for this user only. Fails with
    /// [`io::ErrorKind::AddrInUse`] while another copy of the app does, or
    /// another program, and with [`io::ErrorKind::AlreadyExists`] on a path
    /// that is no socket. Holds a lock on a `.lock` file beside it. Call inside
    /// a Tokio runtime.
    pub fn bind(socket: impl AsRef<Path>) -> Result<Self> {
        let socket = socket.as_ref();
        let taken = |kind, why: &str| {
            let e = io::Error::new(kind, format!("{} {why}", socket.display()));
            Err(e.into())
        };
        if let Some(dir) = socket.parent().filter(|dir| !dir.exists()) {
            create_private_dir(dir)?;
        }
        // Before the look at the socket: two copies that start at once would
        // both find it free, and one would unlink the other's.
        let mut lock = socket.as_os_str().to_owned();
        lock.push(".lock");
        let one = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .private()
            .open(lock)?;
        match one.try_lock() {
            Err(TryLockError::Error(e)) => return Err(e.into()),
            Ok(()) if !local::answers(socket) => {}
            _ => return taken(io::ErrorKind::AddrInUse, "is another app's"),
        }
        #[cfg(unix)]
        if let Ok(found) = std::fs::symlink_metadata(socket)
            && !std::os::unix::fs::FileTypeExt::is_socket(&found.file_type())
        {
            return taken(io::ErrorKind::AlreadyExists, "is no socket");
        }
        let listener = local::listen(socket)?;
        let (sender, calls) = mpsc::unbounded_channel();
        let accepting = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    // Out of descriptors or an aborted connection.
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                };
                let sender = sender.clone();
                tokio::spawn(async move {
                    if let Some(call) = read(stream).await {
                        let _ = sender.send(call);
                    }
                });
            }
        });
        Ok(Self {
            calls,
            accepting,
            _one: one,
        })
    }

    /// The next request. Answer each one: the service waits 3 seconds, and
    /// 25 for [`AppRequest::Forget`]. Cancellation safe.
    pub async fn next(&mut self) -> AppCall {
        match self.calls.recv().await {
            Some(call) => call,
            // The runtime is shutting down.
            None => std::future::pending().await,
        }
    }
}

impl Drop for AppListener {
    fn drop(&mut self) {
        self.accepting.abort();
    }
}

/// The request of one connection; `None` for one that sent none in time.
/// A line this version does not know is refused here.
async fn read(mut stream: local::Stream) -> Option<AppCall> {
    let mut line = String::new();
    let mut reader = BufReader::new((&mut stream).take(MAX_LINE));
    tokio::time::timeout(READ_WITHIN, reader.read_line(&mut line))
        .await
        .ok()?
        .ok()?;
    // A line cut off at the limit is no request, even if a prefix parses.
    let request = line.strip_suffix('\n').and_then(|line| line.parse().ok());
    let Some(request) = request else {
        let _ = stream.write_all(b"unknown request\n").await;
        return None;
    };
    Some(AppCall { request, stream })
}

/// One [`AppRequest`] and the connection its answer goes to. Answer it with
/// [`Self::accept`] or [`Self::refuse`]: when it is only dropped, the service
/// takes the app for gone, starts it and asks again.
#[derive(Debug)]
pub struct AppCall {
    pub request: AppRequest,
    stream: local::Stream,
}

impl AppCall {
    /// The app does it, or for [`AppRequest::Forget`] did it.
    pub async fn accept(self) -> Result<()> {
        let answer = match self.request {
            AppRequest::Forget { .. } => "gone\n",
            _ => "ok\n",
        };
        self.answer(answer).await
    }

    /// The app does not do it. A store it could not delete now comes again.
    pub async fn refuse(self) -> Result<()> {
        let answer = match self.request {
            AppRequest::Forget { .. } => "kept\n",
            _ => "refused\n",
        };
        self.answer(answer).await
    }

    async fn answer(mut self, answer: &str) -> Result<()> {
        self.stream.write_all(answer.as_bytes()).await?;
        Ok(self.stream.flush().await?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_whole_requests_parse() {
        let store = "0f".repeat(16);
        let host = |store: Option<&str>| AppRequest::Host {
            token: "abc".into(),
            store: store.map(str::to_owned),
        };
        assert_eq!("open".parse(), Ok(AppRequest::Open));
        assert_eq!("host abc".parse(), Ok(host(None)));
        assert_eq!(
            format!("host abc {store}").parse(),
            Ok(host(Some(store.as_str())))
        );
        assert_eq!(
            format!("forget {store}").parse(),
            Ok(AppRequest::Forget {
                store: store.clone()
            })
        );
        for line in [
            "",
            "open window",
            "host",
            "host ",
            "host a-b",
            "host abc 0f",
            &format!("host abc {store} x"),
            "forget 0f",
        ] {
            assert_eq!(line.parse::<AppRequest>(), Err(UnknownRequest), "{line:?}");
        }
        assert_eq!(format!("{:?}", host(Some(&store))), "Host");
    }

    async fn ask(socket: &Path, line: &str) -> String {
        let mut stream = local::Stream::connect(socket).await.unwrap();
        stream.write_all(line.as_bytes()).await.unwrap();
        let mut answer = String::new();
        BufReader::new(stream).read_line(&mut answer).await.unwrap();
        answer
    }

    /// The path in a registration is typed by hand.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_file_in_the_sockets_place_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("notes.txt");
        std::fs::write(&file, "mine").unwrap();
        let Err(crate::Error::Io(refused)) = AppListener::bind(&file) else {
            panic!("it listened in place of a file");
        };
        assert_eq!(refused.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "mine");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn of_copies_that_start_at_once_one_listens() {
        let dir = tempfile::tempdir().unwrap();
        let socket = &dir.path().join("app.sock");
        let all = (0..8).map(|_| {
            let socket = socket.clone();
            tokio::task::spawn_blocking({
                let runtime = tokio::runtime::Handle::current();
                move || runtime.block_on(async { AppListener::bind(socket) })
            })
        });
        let mut listening = Vec::new();
        for copy in all.collect::<Vec<_>>() {
            listening.extend(copy.await.unwrap());
        }
        assert_eq!(listening.len(), 1);
        assert!(local::answers(socket));
    }

    #[tokio::test]
    async fn requests_are_answered_and_a_second_app_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("mine").join("app.sock");
        let mut app = AppListener::bind(&socket).unwrap();
        let Err(crate::Error::Io(taken)) = AppListener::bind(&socket) else {
            panic!("a second app took the socket");
        };
        assert_eq!(taken.kind(), io::ErrorKind::AddrInUse);

        let forget = format!("forget {}\n", "0f".repeat(16));
        let answers = async {
            [
                ask(&socket, "open\n").await,
                ask(&socket, "open\n").await,
                ask(&socket, "dance\n").await,
                ask(&socket, &forget).await,
                ask(&socket, &forget).await,
            ]
        };
        let serving = async {
            app.next().await.accept().await.unwrap();
            app.next().await.refuse().await.unwrap();
            app.next().await.accept().await.unwrap();
            app.next().await.refuse().await.unwrap();
        };
        let (answers, ()) = tokio::join!(answers, serving);
        assert_eq!(
            answers,
            ["ok\n", "refused\n", "unknown request\n", "gone\n", "kept\n"]
        );
    }
}
