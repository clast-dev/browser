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
const MAX_HELLO: usize = 8 << 10;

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
    /// the connection too, with an error, and so does a service that takes
    /// nothing for that long. The other end then has to send some request
    /// more often than that.
    pub async fn bridge(
        &self,
        input: impl AsyncRead + Unpin,
        mut output: impl AsyncWrite + Unpin,
        silence_limit: Option<Duration>,
    ) -> Result<()> {
        let silent = "the other side sent nothing";
        let mut input = BufReader::new(input);
        let mut first = Vec::new();
        while !first.ends_with(b"\n") {
            let part = within(silence_limit, silent, input.fill_buf()).await??;
            if part.is_empty() && first.is_empty() {
                return Ok(());
            }
            let end = part.iter().position(|b| *b == b'\n');
            let n = end.map_or(part.len(), |end| end + 1);
            if n == 0 || first.len() + n > MAX_HELLO {
                return Err(Error::Protocol("the first message has no end".into()));
            }
            first.extend_from_slice(&part[..n]);
            input.consume(n);
        }
        let first = self.with_owner_token(first).await?;
        let (mut read, mut write) = Stream::connect(&self.socket).await?.into_split();
        let up = async {
            let mut part = first;
            let mut taken = true;
            loop {
                if taken {
                    let stuck = "the service took nothing";
                    let sent = within(silence_limit, stuck, write.write_all(&part)).await?;
                    // After the service hung up, what it said before, such as
                    // why it refused, is still on its way down. Only the end
                    // of `input` matters until then.
                    taken = sent.is_ok();
                }
                part.resize(PART, 0);
                match within(silence_limit, silent, input.read(&mut part)).await?? {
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

/// What `step` gives, or `why` when it takes longer than `limit`.
async fn within<T>(limit: Option<Duration>, why: &str, step: impl Future<Output = T>) -> Result<T> {
    let Some(limit) = limit else {
        return Ok(step.await);
    };
    tokio::time::timeout(limit, step)
        .await
        .map_err(|_| Error::Protocol(format!("{why} for {} s", limit.as_secs_f64())))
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

#[cfg(test)]
mod tests {
    use super::*;
    use clast_browser_os::local::Listener;
    use tokio::io::duplex;

    const LIMIT: Option<Duration> = Some(Duration::from_millis(300));
    const SOON: Duration = Duration::from_secs(20);
    const HELLO: &[u8] = b"{\"type\":\"hello\",\"protocol\":3,\"token\":\"t\"}\n";

    fn endpoint(dir: &tempfile::TempDir) -> (Endpoint, Listener) {
        let socket = dir.path().join("browser.sock");
        let listener = Listener::bind(&socket).unwrap();
        let endpoint = Endpoint {
            socket,
            state_dir: None,
            token: None,
            host_token: None,
        };
        (endpoint, listener)
    }

    #[tokio::test]
    async fn a_service_that_stops_reading_does_not_hide_the_silence() {
        let dir = tempfile::tempdir().unwrap();
        let (endpoint, listener) = endpoint(&dir);
        let stuck = tokio::spawn(async move {
            let accepted = listener.accept().await.unwrap();
            std::future::pending::<()>().await;
            drop(accepted);
        });
        let (mut person, input) = duplex(PART);
        let (output, _replies) = duplex(PART);
        let typing = tokio::spawn(async move {
            person.write_all(HELLO).await.unwrap();
            // More than any socket keeps for a reader.
            let _ = person.write_all(&vec![b'x'; 32 << 20]).await;
            person
        });
        let ended = tokio::time::timeout(SOON, endpoint.bridge(input, output, LIMIT)).await;
        assert!(ended.expect("it ends").is_err());
        typing.abort();
        stuck.abort();
    }

    #[tokio::test]
    async fn a_reply_nobody_takes_does_not_outlive_the_person() {
        let dir = tempfile::tempdir().unwrap();
        let (endpoint, listener) = endpoint(&dir);
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            stream.write_all(&vec![b'x'; 1024]).await.unwrap();
        });
        let (mut person, input) = duplex(PART);
        // Too small for the reply, and never read.
        let (output, _replies) = duplex(16);
        let typing = tokio::spawn(async move {
            person.write_all(HELLO).await.unwrap();
            // Until the service has hung up, and some more.
            for _ in 0..20 {
                person.write_all(HELLO).await.unwrap();
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });
        let ended = tokio::time::timeout(SOON, endpoint.bridge(input, output, None)).await;
        ended.expect("it ends").unwrap();
        typing.await.unwrap();
    }

    #[tokio::test]
    async fn a_first_message_that_comes_slowly_is_not_silence() {
        let dir = tempfile::tempdir().unwrap();
        let (endpoint, listener) = endpoint(&dir);
        let heard = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut hello = vec![0; HELLO.len()];
            stream.read_exact(&mut hello).await.unwrap();
            hello
        });
        let (mut person, input) = duplex(PART);
        let (output, _replies) = duplex(PART);
        let typing = tokio::spawn(async move {
            for part in HELLO.chunks(4) {
                person.write_all(part).await.unwrap();
                tokio::time::sleep(Duration::from_millis(60)).await;
            }
        });
        let ended = tokio::time::timeout(SOON, endpoint.bridge(input, output, LIMIT)).await;
        ended.expect("it ends").unwrap();
        typing.await.unwrap();
        assert_eq!(heard.await.unwrap(), HELLO);
    }
}
