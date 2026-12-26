//! One connection to this machine's service for a client on another machine,
//! carried over any pair of byte streams, such as `ssh`'s.

use std::collections::VecDeque;
use std::io;
use std::sync::Mutex;
use std::time::Duration;

use clast_browser_os::local::{Stream, write_taken};
use tokio::io::{
    AsyncBufReadExt as _, AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, BufReader,
};
use tokio::sync::{Notify, mpsc};

use clast_browser_protocol::v4::{IMAGE_HEADER_LEN, ImageHeader};

use crate::endpoint::{no_state_dir, owner_token};
use crate::v4::SEEN;
use crate::{Endpoint, Error, Result};

/// A first message longer than this is refused, as the service does.
const MAX_HELLO: usize = 8 << 10;

/// At most this much is carried at once.
const PART: usize = 64 << 10;

/// This many parts wait for a service that is slow to take them.
const MAX_WAITING: usize = 16;

/// How long the service gets to take what came before the input ended.
const LAST_WORDS: Duration = Duration::from_secs(1);

/// No picture goes out while this much of earlier ones may still be on the
/// way. A large one travels alone, small ones keep a long line busy.
const MAX_UNSEEN: usize = 256 << 10;

/// The service waits while this much of its replies is not sent.
const MAX_UNSENT: usize = 4 << 20;

/// How [`Endpoint::bridge`] treats the network between it and the other end.
#[derive(Debug, Clone, Copy, Default)]
pub struct BridgeOptions {
    /// Hearing nothing from the other end for this long ends the connection
    /// with an error, because a network can fail without closing it. The
    /// other end then has to send something more often than that.
    pub silence_limit: Option<Duration>,
    /// Keeps the pictures of a protocol 4 watch from queueing on a slow line,
    /// where each would be seconds old when it arrives. The other end then
    /// has to send the line `{"type":"seen"}` for each picture it received.
    /// Until it has, only the newest one of each watch is kept for it.
    pub newest_picture: bool,
}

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
    pub async fn bridge(
        &self,
        input: impl AsyncRead + Unpin,
        mut output: impl AsyncWrite + Unpin,
        options: BridgeOptions,
    ) -> Result<()> {
        let BridgeOptions {
            silence_limit,
            newest_picture,
        } = options;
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
        let outbox = Outbox::default();
        let listen = async {
            let mut acknowledged = Acknowledged::default();
            let mut part = first;
            loop {
                let next = async {
                    // It was all acknowledgements when nothing is left.
                    if !part.is_empty() {
                        // The receiver lives as long as this does.
                        let _ = parts.send(part).await;
                    }
                    let mut part = vec![0; PART];
                    let n = input.read(&mut part).await?;
                    part.truncate(n);
                    io::Result::Ok(part)
                };
                part = within(silence_limit, next).await??;
                if part.is_empty() {
                    drop(parts);
                    return Result::Ok(());
                }
                if newest_picture {
                    outbox.seen(acknowledged.take_from(&mut part));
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
        let down = async {
            if newest_picture {
                outbox.carry(&mut read, &mut output).await
            } else {
                carry(&mut read, &mut output).await
            }
        };
        tokio::select! {
            ended = up => ended,
            carried = down => match carried {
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

/// Finds [`SEEN`] in what the other end sends, in whatever parts it comes.
#[derive(Default)]
struct Acknowledged {
    /// How much of `SEEN` the current line has matched. `None` once it is
    /// another line.
    matched: Option<usize>,
    in_line: bool,
}

impl Acknowledged {
    /// Takes the acknowledgements out of `part` and counts them.
    fn take_from(&mut self, part: &mut Vec<u8>) -> usize {
        let mut count = 0;
        let mut rest = Vec::with_capacity(part.len());
        for &byte in part.iter() {
            if !self.in_line {
                (self.in_line, self.matched) = (true, Some(0));
            }
            if let Some(matched) = self.matched {
                if byte == SEEN[matched] {
                    self.matched = Some(matched + 1);
                    if matched + 1 == SEEN.len() {
                        self.in_line = false;
                        count += 1;
                    }
                    continue;
                }
                rest.extend_from_slice(&SEEN[..matched]);
                self.matched = None;
            }
            rest.push(byte);
            self.in_line = byte != b'\n';
        }
        *part = rest;
        count
    }
}

/// What the service said and the other end did not get yet, for an end that
/// acknowledges pictures.
#[derive(Default)]
struct Outbox {
    held: Mutex<Held>,
    changed: Notify,
    sent: Notify,
}

#[derive(Default)]
struct Held {
    /// Everything but the pictures of watches, in order.
    messages: VecDeque<Vec<u8>>,
    unsent: usize,
    /// The newest picture of each watch, by the watch's id.
    pictures: VecDeque<(u64, Vec<u8>)>,
    /// The sizes of the pictures sent and not acknowledged.
    unseen: VecDeque<usize>,
    ended: bool,
}

impl Held {
    fn next(&mut self) -> Option<Vec<u8>> {
        if let Some(message) = self.messages.pop_front() {
            self.unsent -= message.len();
            return Some(message);
        }
        if self.unseen.iter().sum::<usize>() >= MAX_UNSEEN {
            return None;
        }
        let (_, picture) = self.pictures.pop_front()?;
        self.unseen.push_back(picture.len());
        Some(picture)
    }
}

impl Outbox {
    fn seen(&self, count: usize) {
        let mut held = self.held.lock().unwrap();
        let count = count.min(held.unseen.len());
        held.unseen.drain(..count);
        self.changed.notify_one();
    }

    /// Copies whole messages until `from` ends.
    async fn carry(
        &self,
        from: &mut (impl AsyncRead + Unpin),
        to: &mut (impl AsyncWrite + Unpin),
    ) -> io::Result<()> {
        let take = async {
            let taken = self.take(from).await;
            self.held.lock().unwrap().ended = true;
            self.changed.notify_one();
            match taken {
                // The service left in the middle of a picture. What it said
                // before that still goes out.
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(()),
                taken => taken,
            }
        };
        tokio::try_join!(take, self.give(to)).map(drop)
    }

    async fn take(&self, from: &mut (impl AsyncRead + Unpin)) -> io::Result<()> {
        let mut from = BufReader::with_capacity(PART, from);
        loop {
            let mut message = Vec::new();
            if from.read_until(b'\n', &mut message).await? == 0 {
                return Ok(());
            }
            let kind = Kind::of(&message);
            if matches!(kind, Kind::Picture(_) | Kind::Screenshot) {
                let mut header = [0; IMAGE_HEADER_LEN];
                from.read_exact(&mut header).await?;
                message.extend_from_slice(&header);
                let start = message.len();
                let image = ImageHeader::decode(&header)?.payload_len();
                message.resize(start + image, 0);
                from.read_exact(&mut message[start..]).await?;
            }
            while self.held.lock().unwrap().unsent > MAX_UNSENT {
                self.sent.notified().await;
            }
            let mut held = self.held.lock().unwrap();
            if let Kind::Picture(watch) = kind {
                // It takes the turn of the one it replaces.
                match held.pictures.iter_mut().find(|(id, _)| *id == watch) {
                    Some((_, older)) => *older = message,
                    None => held.pictures.push_back((watch, message)),
                }
            } else {
                if let Kind::End(watch) = kind {
                    held.pictures.retain(|(id, _)| *id != watch);
                }
                held.unsent += message.len();
                held.messages.push_back(message);
            }
            self.changed.notify_one();
        }
    }

    async fn give(&self, to: &mut (impl AsyncWrite + Unpin)) -> io::Result<()> {
        loop {
            let (next, ended) = {
                let mut held = self.held.lock().unwrap();
                (held.next(), held.ended)
            };
            match next {
                Some(message) => {
                    to.write_all(&message).await?;
                    to.flush().await?;
                    self.sent.notify_one();
                }
                None if ended => return Ok(()),
                None => self.changed.notified().await,
            }
        }
    }
}

/// What a line of the service is.
enum Kind {
    /// A picture of the watch with this id follows.
    Picture(u64),
    /// Its image follows.
    Screenshot,
    /// The watch with this id says nothing after this.
    End(u64),
    Other,
}

impl Kind {
    fn of(line: &[u8]) -> Self {
        // Not as a `ServerMessage`: a newer service may say more.
        let Ok(message) = serde_json::from_slice::<serde_json::Value>(line) else {
            return Self::Other;
        };
        match (message["type"].as_str(), message["stream_id"].as_u64()) {
            (Some("frame"), Some(watch)) => Self::Picture(watch),
            (Some("stream_end"), Some(stream)) => Self::End(stream),
            (Some("response"), _) if message["result"]["screenshot"].is_object() => {
                Self::Screenshot
            }
            _ => Self::Other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clast_browser_os::local::Listener;
    use clast_browser_protocol::v4::ImageKind;
    use tokio::io::{DuplexStream, duplex};
    use tokio::sync::oneshot;

    const NO_LIMIT: BridgeOptions = BridgeOptions {
        silence_limit: None,
        newest_picture: false,
    };
    const LIMIT: BridgeOptions = BridgeOptions {
        silence_limit: Some(Duration::from_millis(300)),
        ..NO_LIMIT
    };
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
        let ended = tokio::time::timeout(SOON, endpoint.bridge(input, output, NO_LIMIT)).await;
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
        let ended = endpoint.bridge(said.as_slice(), output, NO_LIMIT);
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
        let ended = endpoint.bridge(longest.as_slice(), output, NO_LIMIT).await;
        ended.unwrap();
        let heard = tokio::time::timeout(SOON, heard).await.unwrap();
        let (heard, _listener) = heard.unwrap();
        assert!(heard == longest);

        let (mut person, input) = duplex(PART);
        let (output, _replies) = duplex(PART);
        person.write_all(&[b'x'; MAX_HELLO]).await.unwrap();
        let ended = tokio::time::timeout(SOON, endpoint.bridge(input, output, NO_LIMIT)).await;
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
        let ended = tokio::time::timeout(SOON, endpoint.bridge(input, output, NO_LIMIT)).await;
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

    /// A picture of `watch`: its line and `size` bytes of `fill`.
    fn picture(watch: u64, fill: u8, size: usize) -> Vec<u8> {
        let line = format!("{{\"type\":\"frame\",\"stream_id\":{watch},\"tab\":\"t\"}}\n");
        let header = ImageHeader::new(ImageKind::Watch, watch, size).unwrap();
        [line.as_bytes(), &header.encode(), &vec![fill; size]].concat()
    }

    /// The person's end of a bridge to a service that says `messages` and
    /// stays. The second tells when it has said them.
    fn bridged(messages: Vec<Vec<u8>>) -> (DuplexStream, oneshot::Receiver<()>) {
        let dir = tempfile::tempdir().unwrap();
        let (endpoint, listener) = endpoint(&dir);
        let (said, all_said) = oneshot::channel();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            for message in messages {
                stream.write_all(&message).await.unwrap();
            }
            let _ = said.send(());
            std::future::pending::<()>().await;
        });
        let (person, far) = duplex(64);
        let (input, output) = tokio::io::split(far);
        let options = BridgeOptions {
            newest_picture: true,
            ..NO_LIMIT
        };
        tokio::spawn(async move {
            let _ = endpoint.bridge(input, output, options).await;
            drop(dir);
        });
        (person, all_said)
    }

    async fn hear(person: &mut DuplexStream, expected: &[u8]) {
        let mut heard = vec![0; expected.len()];
        let read = tokio::time::timeout(SOON, person.read_exact(&mut heard)).await;
        read.expect("it comes").unwrap();
        assert!(heard == expected, "another message came");
    }

    #[tokio::test]
    async fn the_newest_picture_of_each_watch_waits_until_the_last_one_arrived() {
        let reply = b"{\"type\":\"response\",\"id\":7}\n".to_vec();
        let mut messages = vec![picture(1, 0, MAX_UNSEEN)];
        messages.extend((1..20).flat_map(|n| [1, 2].map(|watch| picture(watch, n, MAX_UNSEEN))));
        messages.push(reply.clone());
        let (mut person, all_said) = bridged(messages);
        person.write_all(HELLO).await.unwrap();
        // Nothing is read here yet, and the service is not held up.
        let said = tokio::time::timeout(SOON, all_said).await;
        said.expect("the service waits for no picture").unwrap();

        hear(&mut person, &picture(1, 0, MAX_UNSEEN)).await;
        // A reply passes the pictures that wait.
        hear(&mut person, &reply).await;
        let early = tokio::time::timeout(Duration::from_millis(200), person.read_u8()).await;
        assert!(early.is_err(), "a picture before the last one was seen");
        for watch in [1, 2] {
            person.write_all(SEEN).await.unwrap();
            hear(&mut person, &picture(watch, 19, MAX_UNSEEN)).await;
        }
    }

    #[tokio::test]
    async fn watches_take_turns_however_often_their_pictures_change() {
        let outbox = Outbox::default();
        let mut turns = Vec::new();
        for _ in 0..6 {
            let new = [1, 2, 3, 1, 2, 3].map(|watch| picture(watch, 0, MAX_UNSEEN));
            outbox.take(&mut new.concat().as_slice()).await.unwrap();
            let sent = outbox.held.lock().unwrap().next().unwrap();
            let Kind::Picture(watch) = Kind::of(sent.split(|b| *b == b'\n').next().unwrap()) else {
                panic!("not a picture");
            };
            turns.push(watch);
            outbox.seen(1);
        }
        assert_eq!(turns, [1, 2, 3, 1, 2, 3]);
    }

    #[tokio::test]
    async fn a_watch_that_ended_sends_no_picture_after_that() {
        let end = b"{\"type\":\"stream_end\",\"stream_id\":1}\n".to_vec();
        let messages = vec![
            picture(1, 0, MAX_UNSEEN),
            picture(1, 1, MAX_UNSEEN),
            picture(2, 2, MAX_UNSEEN),
            end.clone(),
        ];
        let (mut person, all_said) = bridged(messages);
        person.write_all(HELLO).await.unwrap();
        let said = tokio::time::timeout(SOON, all_said).await;
        said.expect("the service waits for no picture").unwrap();
        hear(&mut person, &picture(1, 0, MAX_UNSEEN)).await;
        hear(&mut person, &end).await;
        person.write_all(SEEN).await.unwrap();
        hear(&mut person, &picture(2, 2, MAX_UNSEEN)).await;
    }

    #[tokio::test]
    async fn the_service_never_hears_an_acknowledgement() {
        let dir = tempfile::tempdir().unwrap();
        let (endpoint, listener) = endpoint(&dir);
        let heard = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut heard = Vec::new();
            // Windows ends a pipe with an error.
            let _ = stream.read_to_end(&mut heard).await;
            heard
        });
        let said = [HELLO, SEEN, SEEN, HELLO, SEEN].concat();
        let (output, _replies) = duplex(PART);
        let options = BridgeOptions {
            newest_picture: true,
            ..NO_LIMIT
        };
        endpoint
            .bridge(said.as_slice(), output, options)
            .await
            .unwrap();
        let heard = tokio::time::timeout(SOON, heard).await.unwrap().unwrap();
        assert_eq!(heard, [HELLO, HELLO].concat());
    }

    #[tokio::test]
    async fn small_pictures_do_not_wait_for_each_other() {
        let messages: Vec<_> = (0..9).map(|n| picture(n, 0, 1000)).collect();
        let (mut person, _) = bridged(messages.clone());
        person.write_all(HELLO).await.unwrap();
        hear(&mut person, &messages.concat()).await;
    }

    #[tokio::test]
    async fn a_screenshot_stays_with_its_reply() {
        let reply =
            b"{\"type\":\"response\",\"id\":7,\"result\":{\"screenshot\":{\"revision\":1}}}\n";
        // It looks like lines, which it is not.
        let image = b"{}\n\n\0\0\0\0\n{}\n";
        let header = ImageHeader::new(ImageKind::Screenshot, 7, image.len()).unwrap();
        let shot = [&reply[..], &header.encode(), image].concat();
        let messages = vec![shot.clone(), shot];
        let (mut person, _) = bridged(messages.clone());
        person.write_all(HELLO).await.unwrap();
        hear(&mut person, &messages.concat()).await;
    }

    #[test]
    fn acknowledgements_are_taken_out_in_whatever_parts_they_come() {
        let near = b"{\"type\":\"seen\",\"id\":1}\n";
        let quoted = br#"{"type":"x","text":"{\"type\":\"seen\"}"}"#;
        let said = [SEEN, near, SEEN, SEEN, quoted, b"\n\n", SEEN, b"{\"ty"].concat();
        let rest = [&near[..], quoted, b"\n\n"].concat();
        for size in 1..said.len() {
            let mut acknowledged = Acknowledged::default();
            let (mut count, mut passed) = (0, Vec::new());
            for part in said.chunks(size) {
                let mut part = part.to_vec();
                count += acknowledged.take_from(&mut part);
                passed.extend(part);
            }
            assert_eq!((count, &passed), (4, &rest), "in parts of {size}");
        }
    }
}
