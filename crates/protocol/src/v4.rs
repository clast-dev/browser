//! Version 4 multiplexes requests, streams and images on a local socket.
//!
//! Use the existing JSON-line `hello` with `protocol: 4`. After authenticating,
//! a service supporting v4 sends the JSON-line [`ServerMessage::Welcome`] with
//! `protocol: 4`. Unsupported versions and failed authentication use the
//! existing `rejected` line and close. A v3 hello still gets the v3 welcome and
//! framing. A client can check `status` on a separate connection before
//! choosing a version. This format applies to token-based `hello` connections.
//!
//! After the welcome, client messages and service control messages are JSON
//! lines. A service image record starts with [`IMAGE_MARKER`] instead and ends
//! after its declared payload length, with no newline. An image's metadata
//! line and binary record are adjacent. Other replies and streams interleave
//! at message boundaries. The service runs changes to a tab in request order.
//! Stop and dialog answers can interrupt work already running on that tab.
//!
//! Bound in-flight requests, streams, and queued output per connection by
//! count and bound output by bytes. Producers never wait for socket writes.
//! Keep at most the newest unsent image (metadata and bytes together) per watch.
//! Workspace subscriptions report dropped events as [`Event::Lagged`]. If
//! reliable output (including replies, stream ends, profile and claim events)
//! cannot be queued, or a socket write times out, close the slow connection
//! and run the usual disconnect cleanup. Queue capacities are service policy.

use std::io;

use serde::{Deserialize, Serialize};

use crate::{CloseReason, ElementShot, ErrorBody, Event, FrameFormat, NoteCapture, Notice, Op};
use crate::{Reply, ReplyIdentity, Role};

pub const PROTOCOL_VERSION: u32 = 4;

/// The framing selected by a service that supports both hello versions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Version {
    V3,
    V4,
}

impl Version {
    /// Accept exactly the version the client requested.
    pub fn negotiate(requested: u32) -> Option<Self> {
        match requested {
            crate::PROTOCOL_VERSION => Some(Self::V3),
            PROTOCOL_VERSION => Some(Self::V4),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMessage {
    /// IDs are chosen by the client and unique for the life of the connection.
    /// `action` keeps the v3 request's receipt semantics.
    Request {
        id: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        action: Option<String>,
        op: Op,
    },
    /// Cancel a pending request, or stop the stream opened with this id.
    /// A canceled request gets one interrupted reply if cancellation wins.
    /// Cancellation does not undo completed changes. A stopped stream gets
    /// one stream end. Unknown and already finished ids are ignored.
    Cancel { id: u64 },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMessage {
    Welcome {
        protocol: u32,
        role: Role,
    },
    /// Successful Subscribe, Watch, NoteClaims, AttachProfile and AttachApp replies open
    /// a stream with the same id. The reply precedes that stream's output.
    /// One NoteClaims stream per connection owns its NoteClaim and NoteRelease
    /// calls and releases their claims when it ends.
    Response {
        id: u64,
        result: Outcome,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        identity: Option<ReplyIdentity>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        close_reason: Option<CloseReason>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        notice: Option<Notice>,
    },
    Event {
        stream_id: u64,
        event: Event,
    },
    /// Immediately followed by a Watch image record with the same stream id.
    Frame {
        stream_id: u64,
        tab: String,
        revision: u64,
        #[serde(default, skip_serializing_if = "FrameFormat::is_png")]
        format: FrameFormat,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        css_width: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        css_height: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        url: Option<String>,
    },
    /// Final message for this stream. Ending it releases only its resources.
    StreamEnd {
        stream_id: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<ErrorBody>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Ok(Reply),
    Err(ErrorBody),
    /// Replaces `Reply::Screenshot` in v4. Immediately after the response
    /// line comes a Screenshot image record with the same request id and
    /// raw PNG bytes.
    Screenshot {
        revision: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        element: Option<ElementShot>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note_capture: Option<NoteCapture>,
    },
}

/// A raw NUL cannot start a JSON message.
pub const IMAGE_MARKER: u8 = 0;
pub const IMAGE_HEADER_LEN: usize = 14;
/// Maximum image payload in bytes. Check the header before allocating.
pub const MAX_IMAGE_BYTES: usize = 64 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ImageKind {
    Watch = 1,
    Screenshot = 2,
}

/// Wire bytes in order: marker (u8), kind (u8), request or stream id (u64),
/// payload length (u32), then raw image bytes. Integers are big endian.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageHeader {
    pub kind: ImageKind,
    pub id: u64,
    payload_len: u32,
}

impl ImageHeader {
    pub fn new(kind: ImageKind, id: u64, payload_len: usize) -> io::Result<Self> {
        if !(1..=MAX_IMAGE_BYTES).contains(&payload_len) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid image length",
            ));
        }
        Ok(Self {
            kind,
            id,
            payload_len: payload_len as u32,
        })
    }

    pub fn payload_len(self) -> usize {
        self.payload_len as usize
    }

    /// Write the encoded header followed by exactly `payload_len` image bytes.
    pub fn encode(self) -> [u8; IMAGE_HEADER_LEN] {
        let mut bytes = [0; IMAGE_HEADER_LEN];
        bytes[0] = IMAGE_MARKER;
        bytes[1] = self.kind as u8;
        bytes[2..10].copy_from_slice(&self.id.to_be_bytes());
        bytes[10..].copy_from_slice(&self.payload_len.to_be_bytes());
        bytes
    }

    pub fn decode(bytes: &[u8; IMAGE_HEADER_LEN]) -> io::Result<Self> {
        if bytes[0] != IMAGE_MARKER {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid image marker",
            ));
        }
        let kind = match bytes[1] {
            1 => ImageKind::Watch,
            2 => ImageKind::Screenshot,
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "unknown image kind",
                ));
            }
        };
        let id = u64::from_be_bytes(bytes[2..10].try_into().unwrap());
        let len = u32::from_be_bytes(bytes[10..].try_into().unwrap());
        Self::new(kind, id, len as usize)
    }
}

/// Decode exactly one complete binary record, borrowing its raw image bytes.
pub fn decode_image_frame(bytes: &[u8]) -> io::Result<(ImageHeader, &[u8])> {
    let (header, payload) = bytes
        .split_first_chunk::<IMAGE_HEADER_LEN>()
        .ok_or(io::ErrorKind::UnexpectedEof)?;
    let header = ImageHeader::decode(header)?;
    match payload.len().cmp(&header.payload_len()) {
        std::cmp::Ordering::Less => Err(io::ErrorKind::UnexpectedEof.into()),
        std::cmp::Ordering::Greater => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "trailing image bytes",
        )),
        std::cmp::Ordering::Equal => Ok((header, payload)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::de::DeserializeOwned;
    use serde_json::{Value, json};
    use std::io::{BufRead, Cursor, Read};

    fn round_trip<T: DeserializeOwned + Serialize>(wire: Value) {
        let decoded: T = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(serde_json::to_value(decoded).unwrap(), wire);
    }

    #[test]
    fn hello_selects_the_requested_version() {
        for (requested, selected) in [(3, Version::V3), (4, Version::V4)] {
            let hello = json!({"type": "hello", "protocol": requested, "token": "test-token"});
            round_trip::<crate::ClientMessage>(hello.clone());
            let crate::ClientMessage::Hello { protocol, .. } =
                serde_json::from_value(hello).unwrap()
            else {
                panic!("expected hello");
            };
            assert_eq!(Version::negotiate(protocol), Some(selected));
        }
        assert_eq!(Version::negotiate(2), None);
        assert_eq!(Version::negotiate(5), None);

        assert_eq!(
            serde_json::to_string(&crate::ServerMessage::Welcome { role: Role::Owner }).unwrap(),
            r#"{"type":"welcome","role":{"kind":"owner"}}"#
        );
        round_trip::<ServerMessage>(json!({
            "type": "welcome", "protocol": 4, "role": {"kind": "owner"}
        }));
    }

    #[test]
    fn request_and_cancel_round_trip() {
        for message in [
            json!({"type": "request", "id": 8, "op": {"op": "subscribe"}}),
            json!({
                "type": "request", "id": 9, "action": "test-action",
                "op": {"op": "back", "tab": "tab-1"}
            }),
            json!({"type": "cancel", "id": 8}),
        ] {
            round_trip::<ClientMessage>(message);
        }
    }

    #[test]
    fn reply_variants_round_trip() {
        for result in [
            json!({"ok": {"kind": "done"}}),
            json!({"err": {"code": "interrupted", "message": "canceled"}}),
            json!({"screenshot": {"revision": 7}}),
        ] {
            round_trip::<ServerMessage>(json!({"type": "response", "id": 9, "result": result}));
        }
    }

    #[test]
    fn stream_messages_round_trip() {
        for message in [
            json!({"type": "event", "stream_id": 8, "event": {"kind": "tab_closed", "tab": "tab-1"}}),
            json!({
                "type": "frame", "stream_id": 9, "tab": "tab-2", "revision": 7,
                "format": "jpeg", "css_width": 800.0, "css_height": 600.0, "url": "https://example.test/"
            }),
            json!({"type": "stream_end", "stream_id": 9}),
            json!({
                "type": "stream_end", "stream_id": 9,
                "error": {"code": "unknown_tab", "message": "tab closed"}
            }),
        ] {
            round_trip::<ServerMessage>(message);
        }
    }

    #[test]
    fn binary_frames_round_trip_between_json_lines() {
        let png_bytes = [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n', 0];
        let id = 0x0102_0304_0506_0708;
        for (kind, tag) in [(ImageKind::Watch, 1), (ImageKind::Screenshot, 2)] {
            let header = ImageHeader::new(kind, id, png_bytes.len()).unwrap();
            let wire = header.encode();
            assert_eq!(wire, [0, tag, 1, 2, 3, 4, 5, 6, 7, 8, 0, 0, 0, 9]);
            let metadata = match kind {
                ImageKind::Watch => json!({
                    "type": "frame", "stream_id": id, "tab": "tab-1", "revision": 7
                }),
                ImageKind::Screenshot => json!({
                    "type": "response", "id": id, "result": {"screenshot": {"revision": 7}}
                }),
            };
            let mut before = serde_json::to_vec(&metadata).unwrap();
            before.push(b'\n');
            let after = b"{\"type\":\"stream_end\",\"stream_id\":9}\n";
            let records = [before.as_slice(), &wire, &png_bytes, after].concat();
            let mut reader = Cursor::new(records);
            let mut line = Vec::new();
            reader.read_until(b'\n', &mut line).unwrap();
            assert_eq!(serde_json::from_slice::<Value>(&line).unwrap(), metadata);
            let mut binary = [0; IMAGE_HEADER_LEN];
            reader.read_exact(&mut binary).unwrap();
            let decoded = ImageHeader::decode(&binary).unwrap();
            assert_eq!(decoded, header);
            let mut payload = vec![0; decoded.payload_len()];
            reader.read_exact(&mut payload).unwrap();
            assert_eq!(payload, png_bytes);
            assert_eq!(
                decode_image_frame(&[binary.as_slice(), &payload].concat()).unwrap(),
                (header, png_bytes.as_slice())
            );
            line.clear();
            reader.read_until(b'\n', &mut line).unwrap();
            assert_eq!(line, after);
        }
    }

    #[test]
    fn binary_frames_reject_malformed_or_truncated_records() {
        let header = ImageHeader::new(ImageKind::Watch, 9, 1).unwrap().encode();
        let frame = [header.as_slice(), &[0xff]].concat();
        for len in 0..frame.len() {
            assert_eq!(
                decode_image_frame(&frame[..len]).unwrap_err().kind(),
                io::ErrorKind::UnexpectedEof
            );
        }
        for (offset, bad_byte) in [(0, b'{'), (1, 255), (10, 255), (13, 0)] {
            let mut malformed = frame.clone();
            malformed[offset] = bad_byte;
            assert_eq!(
                decode_image_frame(&malformed).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
        }
        let mut trailing = frame;
        trailing.push(0);
        assert_eq!(
            decode_image_frame(&trailing).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert!(ImageHeader::new(ImageKind::Watch, 9, MAX_IMAGE_BYTES).is_ok());
        assert!(ImageHeader::new(ImageKind::Watch, 9, MAX_IMAGE_BYTES + 1).is_err());
    }
}
