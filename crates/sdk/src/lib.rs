//! Client for the clast browser service (0.x, Chromium-only).
//!
//! ```no_run
//! # async fn demo(owner_token: &str) -> Result<(), clast_browser_sdk::Error> {
//! use clast_browser_sdk::Client;
//! let socket = "/run/user/1000/clast-browser.sock";
//! let grant = Client::connect(socket, owner_token).await?.create_workspace().await?;
//! let mut ws = Client::connect(socket, &grant.token).await?;
//! let tab = ws.open_tab(Some("https://example.com")).await?;
//! let snap = ws.snapshot(&tab).await?;
//! println!("{}", snap.content.marked());
//! # Ok(()) }
//! ```

use std::path::Path;

use base64::Engine as _;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};

use clast_browser_protocol::{ClientMessage, Op, Outcome, PROTOCOL_VERSION, Reply, ServerMessage};
pub use clast_browser_protocol::{ErrorBody, ErrorCode, Role, Snapshot, Untrusted};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("socket: {0}")]
    Io(#[from] std::io::Error),
    #[error("protocol: {0}")]
    Protocol(String),
    /// The service refused the connection (bad token, version).
    #[error("rejected: {0:?}")]
    Rejected(ErrorBody),
    /// The service ran the request and it failed.
    #[error("{:?}: {}", .0.code, .0.message)]
    Service(ErrorBody),
}

impl Error {
    pub fn code(&self) -> Option<ErrorCode> {
        match self {
            Error::Rejected(b) | Error::Service(b) => Some(b.code),
            _ => None,
        }
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// A workspace created by an owner connection; hand `token` to its client.
#[derive(Debug, Clone)]
pub struct WorkspaceGrant {
    pub workspace: String,
    pub token: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tab(pub String);

#[derive(Debug, Clone)]
pub struct TabInfo {
    pub url: String,
    pub title: Untrusted,
}

/// One authenticated connection. Requests run one at a time; open another
/// connection with the same token for concurrent work in one workspace.
pub struct Client {
    reader: BufReader<OwnedReadHalf>,
    writer: OwnedWriteHalf,
    next_id: u64,
    role: Role,
    /// Set while a request waits for its response. Still set when the next
    /// request starts means a caller dropped the previous one mid-flight
    /// (a timeout or `select!`): its response may still be on the wire, so
    /// this connection can no longer pair replies with requests.
    in_flight: bool,
}

impl Client {
    pub async fn connect(socket: impl AsRef<Path>, token: &str) -> Result<Self> {
        let (read, writer) = UnixStream::connect(socket).await?.into_split();
        let mut client = Self {
            reader: BufReader::new(read),
            writer,
            next_id: 1,
            role: Role::Owner,
            in_flight: false,
        };
        client
            .send(&ClientMessage::Hello {
                protocol: PROTOCOL_VERSION,
                token: token.to_owned(),
            })
            .await?;
        match client.recv().await? {
            ServerMessage::Welcome { role } => client.role = role,
            ServerMessage::Rejected { error } => return Err(Error::Rejected(error)),
            other => return Err(Error::Protocol(format!("expected welcome, got {other:?}"))),
        }
        Ok(client)
    }

    pub fn role(&self) -> &Role {
        &self.role
    }

    /// Owner only: a new isolated workspace in the shared browser.
    pub async fn create_workspace(&mut self) -> Result<WorkspaceGrant> {
        match self.request(Op::CreateWorkspace).await? {
            Reply::Workspace { workspace, token } => Ok(WorkspaceGrant { workspace, token }),
            other => Err(unexpected(other)),
        }
    }

    pub async fn open_tab(&mut self, url: Option<&str>) -> Result<Tab> {
        match self
            .request(Op::OpenTab {
                url: url.map(str::to_owned),
            })
            .await?
        {
            Reply::Tab { tab } => Ok(Tab(tab)),
            other => Err(unexpected(other)),
        }
    }

    /// URL and title of the tab's current document. The title is page text.
    pub async fn tab_info(&mut self, tab: &Tab) -> Result<TabInfo> {
        match self.request(Op::TabInfo { tab: tab.0.clone() }).await? {
            Reply::TabInfo { url, title } => Ok(TabInfo { url, title }),
            other => Err(unexpected(other)),
        }
    }

    pub async fn navigate(&mut self, tab: &Tab, url: &str) -> Result<()> {
        self.done(Op::Navigate {
            tab: tab.0.clone(),
            url: url.to_owned(),
        })
        .await
    }

    pub async fn snapshot(&mut self, tab: &Tab) -> Result<Snapshot> {
        match self.request(Op::Snapshot { tab: tab.0.clone() }).await? {
            Reply::Snapshot(s) => Ok(s),
            other => Err(unexpected(other)),
        }
    }

    pub async fn click(&mut self, tab: &Tab, r: &str) -> Result<()> {
        self.done(Op::Click {
            tab: tab.0.clone(),
            r#ref: r.to_owned(),
        })
        .await
    }

    pub async fn type_text(&mut self, tab: &Tab, r: &str, text: &str) -> Result<()> {
        self.done(Op::Type {
            tab: tab.0.clone(),
            r#ref: r.to_owned(),
            text: text.to_owned(),
        })
        .await
    }

    /// PNG bytes of the tab's viewport.
    pub async fn screenshot(&mut self, tab: &Tab) -> Result<Vec<u8>> {
        match self.request(Op::Screenshot { tab: tab.0.clone() }).await? {
            Reply::Screenshot { png_base64 } => base64::engine::general_purpose::STANDARD
                .decode(png_base64)
                .map_err(|e| Error::Protocol(format!("screenshot: {e}"))),
            other => Err(unexpected(other)),
        }
    }

    async fn done(&mut self, op: Op) -> Result<()> {
        match self.request(op).await? {
            Reply::Done => Ok(()),
            other => Err(unexpected(other)),
        }
    }

    async fn request(&mut self, op: Op) -> Result<Reply> {
        if self.in_flight {
            return Err(Error::Protocol(
                "an earlier request on this connection was cancelled before its reply; connect again"
                    .into(),
            ));
        }
        self.in_flight = true;
        let reply = self.exchange(op).await;
        self.in_flight = false;
        reply
    }

    async fn exchange(&mut self, op: Op) -> Result<Reply> {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&ClientMessage::Request { id, op }).await?;
        match self.recv().await? {
            ServerMessage::Response { id: got, result } if got == id => match result {
                Outcome::Ok(reply) => Ok(reply),
                Outcome::Err(body) => Err(Error::Service(body)),
            },
            ServerMessage::Rejected { error } => Err(Error::Rejected(error)),
            other => Err(Error::Protocol(format!("unexpected message {other:?}"))),
        }
    }

    async fn send(&mut self, msg: &ClientMessage) -> Result<()> {
        let mut line = serde_json::to_vec(msg).map_err(|e| Error::Protocol(e.to_string()))?;
        line.push(b'\n');
        self.writer.write_all(&line).await?;
        Ok(())
    }

    async fn recv(&mut self) -> Result<ServerMessage> {
        let mut line = String::new();
        if self.reader.read_line(&mut line).await? == 0 {
            return Err(Error::Protocol("service closed the connection".into()));
        }
        serde_json::from_str(&line).map_err(|e| Error::Protocol(format!("{e}: {line}")))
    }
}

fn unexpected(reply: Reply) -> Error {
    Error::Protocol(format!("unexpected reply {reply:?}"))
}
