//! The service on this machine, for all its sessions or for one alone.

use std::sync::{Arc, OnceLock};

use crate::{
    Client, Endpoint, Error, ErrorBody, ErrorCode, Result, SessionInfo, Tab, TabSummary, Watch,
};

/// An [`Endpoint`] for what a person does with the tabs of its agents. With
/// [`LocalEndpoint::for_session`] it is for one session alone.
#[derive(Clone, Debug)]
pub struct LocalEndpoint {
    endpoint: Endpoint,
    /// The id of the only session this is for, and when it was made, once
    /// known. Clones share that.
    session: Option<(String, Arc<OnceLock<u64>>)>,
}

impl From<Endpoint> for LocalEndpoint {
    fn from(endpoint: Endpoint) -> Self {
        Self {
            endpoint,
            session: None,
        }
    }
}

impl From<&Endpoint> for LocalEndpoint {
    fn from(endpoint: &Endpoint) -> Self {
        endpoint.clone().into()
    }
}

impl LocalEndpoint {
    /// For the session `id` made at `created_ms` ([`SessionInfo::created_ms`])
    /// and no other: each connection this hands out has it. A service that
    /// restarted can have given the id to a later session; every call then
    /// fails with [`ErrorCode::UnknownSession`]. Without a time, the session
    /// is the one that the first connection of this or a clone finds.
    ///
    /// The clients and calls are the owner's all the same, and go to the
    /// session that the caller names.
    pub fn for_session(mut self, id: &str, created_ms: Option<u64>) -> Self {
        let made = created_ms.map_or_else(OnceLock::new, OnceLock::from);
        self.session = Some((id.to_owned(), Arc::new(made)));
        self
    }

    /// When the only session this is for was made, once known.
    pub fn created_ms(&self) -> Option<u64> {
        self.session.as_ref()?.1.get().copied()
    }

    /// The service itself, for what is not about one session.
    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    /// As [`Endpoint::list_sessions`].
    pub async fn list_sessions(&self) -> Result<Vec<SessionInfo>> {
        let mut client = self.endpoint.driver().await?;
        self.check(&mut client).await
    }

    /// As [`Endpoint::session_tabs`].
    pub async fn session_tabs(&self, session: &str) -> Result<Vec<TabSummary>> {
        self.driver().await?.browser().session_tabs(session).await
    }

    /// As [`Endpoint::watch`].
    pub async fn watch(&self, session: &str, tab: &Tab) -> Result<Watch> {
        Watch::open(self.driver().await?, session, tab).await
    }

    /// As [`Endpoint::driver`].
    pub async fn driver(&self) -> Result<Client> {
        let mut client = self.endpoint.driver().await?;
        if self.session.is_some() {
            self.check(&mut client).await?;
        }
        Ok(client)
    }

    /// The sessions, if the only one this is for is among them.
    async fn check(&self, client: &mut Client) -> Result<Vec<SessionInfo>> {
        let list = client.browser().list_sessions().await?;
        if let Some((id, made)) = &self.session {
            find_session(&list, id, |found| *made.get_or_init(|| found) == found)?;
        }
        Ok(list)
    }
}

/// Fails unless `list` has the session `id` and its time is the right one.
pub(crate) fn find_session(
    list: &[SessionInfo],
    id: &str,
    made: impl Fn(u64) -> bool,
) -> Result<()> {
    match list.iter().any(|s| s.id == id && made(s.created_ms)) {
        true => Ok(()),
        false => Err(Error::Service(ErrorBody {
            code: ErrorCode::UnknownSession,
            message: format!("session {id} ended"),
        })),
    }
}
