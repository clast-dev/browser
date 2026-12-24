//! The connection between a client and the service, named by a path.
//!
//! On Unix it is a socket at that path. On Windows it is a named pipe whose
//! name is made from the path, and nothing is created there. Either way only
//! this user can connect, and a client never talks to another user's
//! service.

#[cfg(unix)]
mod system {
    use std::io;
    use std::path::Path;

    pub use tokio::net::unix::{OwnedReadHalf as ReadHalf, OwnedWriteHalf as WriteHalf};
    pub use tokio::net::{UnixListener as Listener, UnixStream as Stream};

    /// Listens at `path` for this user only, replacing a dead service's
    /// socket.
    pub fn listen(path: &Path) -> io::Result<Listener> {
        // A leftover socket would make bind fail.
        let _ = std::fs::remove_file(path);
        let listener = Listener::bind(path)?;
        let mode = std::os::unix::fs::PermissionsExt::from_mode(0o600);
        std::fs::set_permissions(path, mode)
            .map_err(|e| io::Error::new(e.kind(), format!("socket mode: {e}")))?;
        Ok(listener)
    }

    /// Whether both paths name one connection.
    pub fn same(a: &Path, b: &Path) -> bool {
        a == b
    }

    /// Whether something listens at `path`.
    pub fn answers(path: &Path) -> bool {
        std::os::unix::net::UnixStream::connect(path).is_ok()
    }

    /// The process at the other end, where the system tells.
    pub fn peer_pid(stream: &Stream) -> Option<u32> {
        u32::try_from(stream.peer_cred().ok()?.pid()?).ok()
    }
}

#[cfg(windows)]
mod system {
    use std::ffi::OsString;
    use std::io;
    use std::os::windows::io::AsRawHandle as _;
    use std::path::Path;
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use std::time::{Duration, Instant};

    use sha2::{Digest as _, Sha256};
    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
    use tokio::net::windows::named_pipe::{
        ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions,
    };
    use tokio::sync::Mutex;
    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_NO_DATA, ERROR_PIPE_BUSY};
    use windows_sys::Win32::System::Pipes::{GetNamedPipeClientProcessId, WaitNamedPipeW};

    use crate::security;

    pub type ReadHalf = tokio::io::ReadHalf<Stream>;
    pub type WriteHalf = tokio::io::WriteHalf<Stream>;

    /// The size of a pipe's buffer in the system.
    const PART: usize = 64 << 10;

    /// How long a client waits while the service makes room for it.
    const BUSY_WITHIN: Duration = Duration::from_secs(5);

    /// The pipe for `path`. Paths differing in case name one file, and so do
    /// `C:\dir` and `\\?\C:\dir`.
    fn pipe_name(path: &Path) -> io::Result<OsString> {
        let path = std::path::absolute(path)?;
        let path = path.as_os_str().to_string_lossy().to_lowercase();
        let path = match path.strip_prefix(r"\\?\unc\") {
            Some(share) => format!(r"\\{share}"),
            None => path.strip_prefix(r"\\?\").unwrap_or(&path).to_owned(),
        };
        let hash = Sha256::digest(path.as_bytes());
        let hash: String = hash[..16].iter().map(|b| format!("{b:02x}")).collect();
        Ok(format!(r"\\.\pipe\clast-browser-{hash}").into())
    }

    /// Whether both paths name one connection.
    pub fn same(a: &Path, b: &Path) -> bool {
        matches!((pipe_name(a), pipe_name(b)), (Ok(a), Ok(b)) if a == b)
    }

    #[cfg(test)]
    #[test]
    fn one_path_names_one_pipe() {
        let pipe = |path: &str| pipe_name(Path::new(path)).unwrap();
        assert_eq!(pipe(r"C:\Dir\b.sock"), pipe(r"\\?\c:\dir\B.sock"));
        assert_eq!(pipe(r"\\host\s\b.sock"), pipe(r"\\?\UNC\host\s\b.sock"));
        assert_ne!(pipe(r"C:\dir\a.sock"), pipe(r"C:\dir\b.sock"));
    }

    #[derive(Debug)]
    pub enum Stream {
        Client(NamedPipeClient),
        Server(NamedPipeServer),
    }

    impl Stream {
        pub async fn connect(path: impl AsRef<Path>) -> io::Result<Self> {
            let name = pipe_name(path.as_ref())?;
            let deadline = Instant::now() + BUSY_WITHIN;
            let client = loop {
                match ClientOptions::new().open(&name) {
                    Err(e)
                        if e.raw_os_error() == Some(ERROR_PIPE_BUSY as i32)
                            && Instant::now() < deadline =>
                    {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    opened => break opened?,
                }
            };
            // Anyone can take a free pipe name, and would be sent a token.
            if !security::is_own_pipe(&client)? {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "another account listens in place of the browser service",
                ));
            }
            Ok(Self::Client(client))
        }

        pub fn into_split(self) -> (ReadHalf, WriteHalf) {
            tokio::io::split(self)
        }
    }

    impl AsyncRead for Stream {
        fn poll_read(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            match self.get_mut() {
                Self::Client(pipe) => Pin::new(pipe).poll_read(cx, buf),
                Self::Server(pipe) => Pin::new(pipe).poll_read(cx, buf),
            }
        }
    }

    impl AsyncWrite for Stream {
        fn poll_write(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            // A pipe takes any write at once and sends it in the background.
            // In parts, a peer that stopped reading holds up the writer, as
            // with a socket.
            let buf = &buf[..buf.len().min(PART)];
            match self.get_mut() {
                Self::Client(pipe) => Pin::new(pipe).poll_write(cx, buf),
                Self::Server(pipe) => Pin::new(pipe).poll_write(cx, buf),
            }
        }

        fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            match self.get_mut() {
                Self::Client(pipe) => Pin::new(pipe).poll_flush(cx),
                Self::Server(pipe) => Pin::new(pipe).poll_flush(cx),
            }
        }

        /// A pipe has no half to close: the other end reads its end once
        /// both halves here are dropped.
        fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            self.poll_flush(cx)
        }
    }

    /// Holds one unconnected pipe, so its name stays this process's.
    #[derive(Debug)]
    pub struct Listener {
        name: OsString,
        next: Mutex<NamedPipeServer>,
    }

    impl Listener {
        /// Fails while any other process listens for `path`.
        pub fn bind(path: impl AsRef<Path>) -> io::Result<Self> {
            let name = pipe_name(path.as_ref())?;
            let next = Mutex::new(instance(&name, true)?);
            Ok(Self { name, next })
        }

        /// The next client. The second value stands for the address a Unix
        /// socket gives.
        pub async fn accept(&self) -> io::Result<(Stream, ())> {
            let mut next = self.next.lock().await;
            loop {
                let connected = next.connect().await;
                // The new one is made before the old one can go.
                let pipe = std::mem::replace(&mut *next, instance(&self.name, false)?);
                match connected {
                    Ok(()) => return Ok((Stream::Server(pipe), ())),
                    // That client left before it was accepted.
                    Err(e) if e.raw_os_error() == Some(ERROR_NO_DATA as i32) => {}
                    Err(e) => return Err(e),
                }
            }
        }
    }

    fn instance(name: &OsString, first: bool) -> io::Result<NamedPipeServer> {
        let only = security::Only::pipe()?;
        let mut attributes = only.attributes();
        // SAFETY: `attributes` is a valid SECURITY_ATTRIBUTES, and `only`
        // keeps its descriptor until the call returned.
        unsafe {
            ServerOptions::new()
                .first_pipe_instance(first)
                .reject_remote_clients(true)
                .create_with_security_attributes_raw(name, (&raw mut attributes).cast())
        }
    }

    /// Listens for `path`, for this user only.
    pub fn listen(path: &Path) -> io::Result<Listener> {
        Listener::bind(path)
    }

    /// Whether something listens for `path`.
    pub fn answers(path: &Path) -> bool {
        let Ok(name) = pipe_name(path) else {
            return false;
        };
        let name = security::wide(&name);
        // SAFETY: a NUL-terminated name. It waits 1 ms and connects nothing.
        let free = unsafe { WaitNamedPipeW(name.as_ptr(), 1) } != 0;
        // Any other error is a pipe that is there and busy.
        free || io::Error::last_os_error().raw_os_error() != Some(ERROR_FILE_NOT_FOUND as i32)
    }

    /// The process at the other end of a connection this process accepted.
    pub fn peer_pid(stream: &Stream) -> Option<u32> {
        let Stream::Server(pipe) = stream else {
            return None;
        };
        let mut pid = 0;
        // SAFETY: an open pipe and a valid out-pointer.
        let known = unsafe { GetNamedPipeClientProcessId(pipe.as_raw_handle(), &mut pid) } != 0;
        known.then_some(pid)
    }
}

use tokio::io::AsyncWriteExt as _;

pub use system::{Listener, ReadHalf, Stream, WriteHalf, answers, listen, peer_pid, same};

/// Writes `message` and fails when the other end left before the system had
/// taken it.
///
/// A plain `write_all` misses that on Windows: a write there ends when it is
/// submitted, and a full pipe can still hold it back. The next write waits
/// for it and gets its error, so the last byte is written on its own. The
/// other end cannot have read the whole message before that, so one that read
/// it and left at once does not look like one that never got it. Only a last
/// byte that is held back alone still counts as taken.
pub async fn write_taken(write: &mut WriteHalf, message: &[u8]) -> std::io::Result<()> {
    let (rest, last) = message.split_at(message.len().saturating_sub(1));
    write.write_all(rest).await?;
    write.write_all(last).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    #[tokio::test]
    async fn clients_talk_to_the_one_listener() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("browser.sock");
        assert!(!answers(&path));
        let absent = Stream::connect(&path).await.unwrap_err();
        assert_eq!(absent.kind(), std::io::ErrorKind::NotFound);

        let listener = listen(&path).unwrap();
        assert!(answers(&path));
        assert!(Listener::bind(&path).is_err(), "the path is taken");
        let serving = tokio::spawn(async move {
            // The first client on Unix is the `answers` above, which left.
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                tokio::spawn(async move {
                    let pid = peer_pid(&stream);
                    let mut asked = [0; 4];
                    if stream.read_exact(&mut asked).await.is_ok() {
                        assert_eq!(pid, Some(std::process::id()));
                        stream.write_all(b"pong").await.unwrap();
                        stream.shutdown().await.unwrap();
                    }
                });
            }
        });
        let ask = async || {
            let (mut read, mut write) = Stream::connect(&path).await.unwrap().into_split();
            write.write_all(b"ping").await.unwrap();
            let mut answer = String::new();
            // Also reads the end of the connection.
            read.read_to_string(&mut answer).await.unwrap();
            answer
        };
        // One leaves without a word, and does not end the listener.
        drop(Stream::connect(&path).await.unwrap());
        let answers = tokio::join!(ask(), ask(), ask());
        assert_eq!(answers, ("pong".into(), "pong".into(), "pong".into()));
        serving.abort();
    }
}
