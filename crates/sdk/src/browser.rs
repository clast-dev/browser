//! Running the browser for the person (feature `browser`): for now, letting
//! a feature or app into a workspace no window shows, with the owner token (#528).

use crate::{Client, GrantEntry, JoinGrant, JoinRole, Op, Reply, Result, Tab, unexpected};

/// A code to hand to an agent, with its expiry in Unix milliseconds.
pub struct TabShare {
    pub code: String,
    pub expires_at: u64,
}

impl std::fmt::Debug for TabShare {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TabShare")
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

impl Client {
    /// The person's side of the browser, with the owner or host token.
    pub fn browser(&mut self) -> Browser<'_> {
        Browser(self)
    }
}

/// Acts for the person; from [`Client::browser`]. Each call uses the handle
/// up: `client.browser().issue_grant(..)`.
pub struct Browser<'a>(&'a mut Client);

impl Browser<'_> {
    /// Host only: creates a ten-minute, single-use code for `tab`.
    /// Copying again replaces the tab's previous unused code.
    pub async fn share_tab(self, tab: &Tab) -> Result<TabShare> {
        match self.0.request(Op::ShareTab { tab: tab.0.clone() }).await? {
            Reply::TabShared { code, expires_at } => Ok(TabShare {
                code: code.0,
                expires_at,
            }),
            other => Err(unexpected(other)),
        }
    }

    /// Host only: cancels the code for `tab` and disconnects its tab grant.
    pub async fn stop_sharing(self, tab: &Tab) -> Result<()> {
        self.0.done(Op::StopSharing { tab: tab.0.clone() }).await
    }

    /// Owner only: lets the feature or app `name` into workspace `session` with no
    /// request, where no window would answer one, such as on a server.
    /// Calling it is the approval. Its grant connects as
    /// [`Role::Feature`](crate::Role::Feature) or [`Role::App`](crate::Role::App)
    /// and lasts until revoked or
    /// the workspace ends. A workspace a window shows answers
    /// [`ErrorCode::Forbidden`](crate::ErrorCode::Forbidden); approve
    /// there instead.
    pub async fn issue_grant(self, session: &str, name: &str, role: JoinRole) -> Result<JoinGrant> {
        let op = Op::IssueGrant {
            session: session.to_owned(),
            name: name.to_owned(),
            role,
        };
        match self.0.request(op).await? {
            Reply::Joined {
                workspace,
                grant,
                token,
            } => Ok(JoinGrant {
                workspace,
                grant,
                token,
            }),
            other => Err(unexpected(other)),
        }
    }

    /// Owner only: the grants of workspace `session` that still work.
    pub async fn grants(self, session: &str) -> Result<Vec<GrantEntry>> {
        let op = Op::ListGrants {
            session: Some(session.to_owned()),
        };
        match self.0.request(op).await? {
            Reply::Grants { grants } => Ok(grants),
            other => Err(unexpected(other)),
        }
    }

    /// Owner only: ends `grant` of workspace `session` and closes its
    /// connections.
    pub async fn revoke_grant(self, session: &str, grant: &str) -> Result<()> {
        let op = Op::RevokeGrant {
            grant: grant.to_owned(),
            session: Some(session.to_owned()),
        };
        self.0.done(op).await
    }
}
