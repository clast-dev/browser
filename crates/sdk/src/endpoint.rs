//! Where a client finds the service and which token it uses. The MCP adapter
//! and the CLI resolve it the same way, from flags or the environment:
//!
//! | Setting        | Variable                  | Default                                  |
//! | -------------- | ------------------------- | ---------------------------------------- |
//! | state dir      | `CLAST_BROWSER_STATE_DIR` | `$XDG_STATE_HOME/clast-browser`, else `~/.local/state/clast-browser` |
//! | socket         | `CLAST_BROWSER_SOCKET`    | `<state dir>/browser.sock`               |
//! | workspace token| `CLAST_BROWSER_TOKEN`     | none: mint one with `<state dir>/owner-token` |
//!
//! Start the daemon with the same paths:
//! `clast-browserd --socket <state dir>/browser.sock --state-dir <state dir>`.

use std::path::{Path, PathBuf};

use crate::{Client, Error, Result};

#[derive(Clone)]
pub struct Endpoint {
    pub socket: PathBuf,
    /// Where the owner token is. `None` when no state dir is configured and
    /// none can be derived (no `HOME`); only minting a workspace needs it.
    pub state_dir: Option<PathBuf>,
    /// A workspace token. Without one, [`Endpoint::workspace_token`] creates
    /// a new workspace with the owner token from the state dir.
    pub token: Option<String>,
}

/// Leaves the token out: it is a credential.
impl std::fmt::Debug for Endpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Endpoint")
            .field("socket", &self.socket)
            .field("state_dir", &self.state_dir)
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

impl Endpoint {
    /// From `CLAST_BROWSER_*` variables, falling back to the defaults above.
    /// An explicit socket and token need no state dir and no `HOME`.
    pub fn from_env() -> Result<Self> {
        let var = |name| std::env::var_os(name).filter(|v| !v.is_empty());
        let state_dir = var("CLAST_BROWSER_STATE_DIR")
            .map(PathBuf::from)
            .or_else(default_state_dir);
        let socket = match (var("CLAST_BROWSER_SOCKET"), &state_dir) {
            (Some(socket), _) => PathBuf::from(socket),
            (None, Some(dir)) => dir.join("browser.sock"),
            (None, None) => return Err(no_state_dir()),
        };
        Ok(Self {
            socket,
            token: var("CLAST_BROWSER_TOKEN").map(|t| t.to_string_lossy().into_owned()),
            state_dir,
        })
    }

    /// The configured workspace token, or a new workspace's token minted with
    /// the owner token. Each call without a configured token makes a new
    /// workspace, so callers keep the result for reconnects.
    pub async fn workspace_token(&self) -> Result<String> {
        self.resolve_workspace_token(false).await
    }

    /// The configured workspace token, or a new hosted workspace's token.
    /// An app should resolve this once and use it for both its host and its
    /// ordinary SDK connections. The host handshake checks the workspace kind.
    pub async fn hosted_workspace_token(&self) -> Result<String> {
        self.resolve_workspace_token(true).await
    }

    async fn resolve_workspace_token(&self, hosted: bool) -> Result<String> {
        if let Some(token) = &self.token {
            return Ok(token.clone());
        }
        let state_dir = self.state_dir.as_deref().ok_or_else(no_state_dir)?;
        let owner = owner_token(state_dir).await?;
        let mut owner = Client::connect(&self.socket, &owner).await?;
        let grant = if hosted {
            owner.create_hosted_workspace().await?
        } else {
            owner.create_workspace().await?
        };
        Ok(grant.token)
    }
}

async fn owner_token(state_dir: &Path) -> Result<String> {
    let path = state_dir.join("owner-token");
    tokio::fs::read_to_string(&path)
        .await
        .map(|t| t.trim().to_owned())
        .map_err(|e| {
            Error::Protocol(format!(
                "no workspace token (CLAST_BROWSER_TOKEN) and no owner token at {}: {e}; is clast-browserd running with --state-dir {}?",
                path.display(),
                state_dir.display()
            ))
        })
}

fn no_state_dir() -> Error {
    Error::Protocol(
        "set CLAST_BROWSER_STATE_DIR or HOME, or CLAST_BROWSER_SOCKET and CLAST_BROWSER_TOKEN"
            .into(),
    )
}

fn default_state_dir() -> Option<PathBuf> {
    let var = |name| std::env::var_os(name).filter(|v| !v.is_empty());
    var("XDG_STATE_HOME")
        .map(|state| PathBuf::from(state).join("clast-browser"))
        .or_else(|| var("HOME").map(|home| PathBuf::from(home).join(".local/state/clast-browser")))
}
