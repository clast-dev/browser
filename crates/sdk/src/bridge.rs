//! One connection to this machine's service for a client on another machine,
//! carried over any pair of byte streams, such as `ssh`'s.

use std::io;
use std::time::Duration;

use clast_browser_os::local::Stream;
use tokio::io::{
    AsyncBufReadExt as _, AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, BufReader,
};

use crate::endpoint::{no_state_dir, owner_token};
use crate::{Endpoint, Error, Result};

/// A first message longer than this is refused, as the service does.
const MAX_HELLO: u64 = 8 << 10;

/// At most this much is carried at once.
const PART: usize = 64 << 10;

impl Endpoint {
    /// Carries one connection to the service on this endpoint between
    /// `input` and `output`, until either side ends.
    ///
    /// The other end speaks the service's protocol. It need not know the
    /// owner token: a `hello` with an empty token gets it here, so whoever
    /// holds the other end acts as the owner, and the token itself never
    /// leaves this machine. Any other message passes unchanged.
    ///
    /// When `input` ends, the connection closes at once, without waiting for
    /// replies: the person's machine is gone, and the service gives a tab
    /// they drove back to its agent. A network can also fail without ending
    /// `input`. With `silence_limit`, nothing from there for that long ends
    /// the connection too, with an error; the other end then has to send
    /// some request more often than that.
    pub async fn bridge(
        &self,
        input: impl AsyncRead + Unpin,
        mut output: impl AsyncWrite + Unpin,
        silence_limit: Option<Duration>,
    ) -> Result<()> {
        let mut input = BufReader::new(input);
        let mut first = Vec::new();
        let mut start = (&mut input).take(MAX_HELLO);
        heard(silence_limit, start.read_until(b'\n', &mut first)).await??;
        if first.is_empty() {
            return Ok(());
        }
        if !first.ends_with(b"\n") {
            return Err(Error::Protocol("the first message has no end".into()));
        }
        let first = self.with_owner_token(first).await?;
        let (mut read, mut write) = Stream::connect(&self.socket).await?.into_split();
        let up = async {
            let mut part = first;
            loop {
                if write.write_all(&part).await.is_err() {
                    // The service hung up. What it said before, such as why
                    // it refused, is still on its way down.
                    return std::future::pending().await;
                }
                part.resize(PART, 0);
                match heard(silence_limit, input.read(&mut part)).await?? {
                    0 => return Ok(()),
                    n => part.truncate(n),
                }
            }
        };
        tokio::select! {
            ended = up => ended,
            carried = carry(&mut read, &mut output) => match carried {
                Err(e) if e.kind() != io::ErrorKind::BrokenPipe => Err(e.into()),
                _ => Ok(()),
            },
        }
    }

    /// `first`, with the owner token in a `hello` that has an empty one.
    async fn with_owner_token(&self, first: Vec<u8>) -> Result<Vec<u8>> {
        // Not as a `ClientMessage`: a newer client's fields must stay.
        let Ok(mut message) = serde_json::from_slice::<serde_json::Value>(&first) else {
            return Ok(first);
        };
        if message["type"] != "hello" || message["token"] != "" {
            return Ok(first);
        }
        let state_dir = self.state_dir.as_deref().ok_or_else(no_state_dir)?;
        message["token"] = owner_token(state_dir).await?.into();
        Ok(format!("{message}\n").into_bytes())
    }
}

/// What `read` gives, unless that takes longer than `limit`.
async fn heard<T>(limit: Option<Duration>, read: impl Future<Output = T>) -> Result<T> {
    let Some(limit) = limit else {
        return Ok(read.await);
    };
    tokio::time::timeout(limit, read).await.map_err(|_| {
        let limit = limit.as_secs_f64();
        Error::Protocol(format!("the other side sent nothing for {limit} s"))
    })
}

/// Copies until `from` ends, each part as soon as it is there.
async fn carry(
    from: &mut (impl AsyncRead + Unpin),
    to: &mut (impl AsyncWrite + Unpin),
) -> io::Result<()> {
    let mut part = vec![0; PART];
    loop {
        let n = from.read(&mut part).await?;
        if n == 0 {
            return Ok(());
        }
        to.write_all(&part[..n]).await?;
        to.flush().await?;
    }
}
