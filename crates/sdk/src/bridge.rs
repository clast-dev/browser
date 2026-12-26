//! One connection to this machine's service for a client on another machine,
//! carried over any pair of byte streams, such as `ssh`'s.

use std::io;
use std::time::Duration;

use clast_browser_os::local::{Stream, write_taken};
use tokio::io::{
    AsyncBufReadExt as _, AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, BufReader,
};
use tokio::sync::mpsc;

use crate::endpoint::{no_state_dir, owner_token};
use crate::{Endpoint, Error, Result};

/// A first message longer than this is refused, as the service does.
const MAX_HELLO: usize = 8 << 10;

/// At most this much is carried at once.
const PART: usize = 64 << 10;

/// This many parts wait for a service that is slow to take them.
const MAX_WAITING: usize = 16;

/// How long the service gets to take what came before the input ended.
const LAST_WORDS: Duration = Duration::from_secs(1);

impl Endpoint {
    /// Carries one connection to the service on this endpoint between
    /// `input` and `output`, until either side ends.
    ///
    /// The other end speaks the service's protocol. It need not know the
    /// owner token: a `hello` with an empty token gets it here, so whoever
    /// holds the other end acts as the owner, and the token itself never
    /// leaves this machine. Any other message passes unchanged.
    ///
    /// When `input` ends, the connection closes without waiting for replies:
    /// the person's machine is gone, and the service gives a tab they drove
    /// back to its agent. It is an error when the service did not take the
    /// last of `input` within a second.
    ///
    /// A network can also fail without ending `input`.
    /// With `silence_limit`, nothing from there for that long ends the
    /// connection too, with an error. The other end then has to send some
    /// request more often than that.
    pub async fn bridge(
        &self,
        input: impl AsyncRead + Unpin,
        mut output: impl AsyncWrite + Unpin,
        silence_limit: Option<Duration>,
    ) -> Result<()> {
        let mut input = BufReader::new(input);
        let mut first = Vec::new();
        while !first.ends_with(b"\n") {
            let part = within(silence_limit, input.fill_buf()).await??;
            if part.is_empty() && first.is_empty() {
                return Ok(());
            }
            let end = part.iter().position(|b| *b == b'\n');
            let n = end.map_or(part.len(), |end| end + 1);
            first.extend_from_slice(&part[..n]);
            input.consume(n);
            let full = first.len() >= MAX_HELLO && !first.ends_with(b"\n");
            if n == 0 || full || first.len() > MAX_HELLO {
                return Err(Error::Protocol("the first message has no end".into()));
            }
        }
        let first = self.with_owner_token(first).await?;
        let (mut read, mut write) = Stream::connect(&self.socket).await?.into_split();
        // Listening does not wait for the service to take what came before,
        // or a service that is stuck would hide that the person is gone.
        let (parts, mut waiting) = mpsc::channel::<Vec<u8>>(MAX_WAITING);
        let listen = async move {
            let mut part = first;
            loop {
                let next = async {
                    // The receiver lives as long as this does.
                    let _ = parts.send(part).await;
                    let mut part = vec![0; PART];
                    let n = input.read(&mut part).await?;
                    part.truncate(n);
                    io::Result::Ok(part)
                };
                part = within(silence_limit, next).await??;
                if part.is_empty() {
                    return Result::Ok(());
                }
            }
        };
        let send = async {
            let mut taken = true;
            while let Some(part) = waiting.recv().await {
                // After the service hung up, what it said before, such as why
                // it refused, is still on its way down. Only the end of
                // `input` matters until then.
                taken = taken && write_taken(&mut write, &part).await.is_ok();
            }
        };
        let up = async {
            let mut send = std::pin::pin!(send);
            tokio::select! {
                ended = listen => ended?,
                () = &mut send => {}
            }
            // What the person did last still counts, if the service takes it.
            tokio::time::timeout(LAST_WORDS, send).await.map_err(|_| {
                Error::Protocol("the service did not take the last input in time".into())
            })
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

/// What `next` hears from the other end, unless that takes longer than
/// `limit`.
async fn within<T>(limit: Option<Duration>, next: impl Future<Output = T>) -> Result<T> {
    let Some(limit) = limit else {
        return Ok(next.await);
    };
    tokio::time::timeout(limit, next).await.map_err(|_| {
        let limit = limit.as_secs_f64();
        Error::Protocol(format!("heard nothing from the other side for {limit} s"))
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
    async fn a_service_that_stops_reading_does_not_hide_that_the_person_left() {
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
            // More than the socket keeps, less than may wait.
            person.write_all(&vec![b'x'; 8 * PART]).await.unwrap();
        });
        let ended = tokio::time::timeout(SOON, endpoint.bridge(input, output, None)).await;
        // What they typed is lost, which must not look like success.
        assert!(ended.expect("it ends").is_err());
        typing.await.unwrap();
        stuck.abort();
    }

    #[tokio::test]
    async fn what_a_person_did_just_before_leaving_arrives_whole() {
        let dir = tempfile::tempdir().unwrap();
        let (endpoint, listener) = endpoint(&dir);
        let heard = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut heard = Vec::new();
            // Windows ends a pipe with an error.
            let _ = stream.read_to_end(&mut heard).await;
            heard
        });
        let mut said = HELLO.to_vec();
        said.extend((0..6 * PART).map(|i| u8::try_from(i % 251).unwrap()));
        let (output, _replies) = duplex(PART);
        let ended = endpoint.bridge(said.as_slice(), output, None);
        let ended = tokio::time::timeout(SOON, ended).await;
        ended.expect("it ends").unwrap();
        let heard = tokio::time::timeout(SOON, heard).await.unwrap().unwrap();
        assert!(heard == said, "lost or changed on the way");
    }

    #[tokio::test]
    async fn a_first_message_may_be_as_long_as_allowed_but_must_end_there() {
        let dir = tempfile::tempdir().unwrap();
        let (endpoint, listener) = endpoint(&dir);
        let mut longest = vec![b'x'; MAX_HELLO];
        longest[MAX_HELLO - 1] = b'\n';
        let heard = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut heard = vec![0; MAX_HELLO];
            stream.read_exact(&mut heard).await.unwrap();
            // A connection needs a listener, also the refused one below.
            (heard, listener)
        });
        let (output, _replies) = duplex(PART);
        let ended = endpoint.bridge(longest.as_slice(), output, None).await;
        ended.unwrap();
        let heard = tokio::time::timeout(SOON, heard).await.unwrap();
        let (heard, _listener) = heard.unwrap();
        assert!(heard == longest);

        let (mut person, input) = duplex(PART);
        let (output, _replies) = duplex(PART);
        person.write_all(&[b'x'; MAX_HELLO]).await.unwrap();
        let ended = tokio::time::timeout(SOON, endpoint.bridge(input, output, None)).await;
        assert!(ended.expect("it ends").is_err());
        drop(person);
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
