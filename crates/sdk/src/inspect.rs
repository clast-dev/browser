//! What a page is made of and what it did: an element's HTML and selectors,
//! console, network, scripts and the site brief (feature `inspect`).

use crate::{
    AccessibilityReport, Client, ConsoleLog, Error, ErrorBody, ErrorCode, Inspected, Level,
    MessageFilter, NetworkFilter, NetworkLog, NetworkMessages, Op, PageScripts, Reply,
    RequestDetails, ResponseBody, Result, ScriptsQuery, SiteBrief, Tab, Target, unexpected,
};

impl Client {
    /// Inspects this connection's tabs.
    pub fn inspect(&mut self) -> Inspector<'_> {
        Inspector(self)
    }
}

/// Reads a tab's elements, console, network and scripts; from
/// [`Client::inspect`]. Each call uses the handle up:
/// `client.inspect().console(..)`.
pub struct Inspector<'a>(&'a mut Client);

impl Inspector<'_> {
    /// The HTML of one element and the selectors that find it, the most
    /// stable first, with credentials as [`REDACTED`](crate::REDACTED). A
    /// selector may match several elements: the first is shown and the rest
    /// are counted. `None` for `depth` or `max_bytes` uses the service's
    /// default.
    pub async fn element(
        self,
        tab: &Tab,
        target: Target,
        depth: Option<u32>,
        max_bytes: Option<u64>,
    ) -> Result<Inspected> {
        let op = Op::Inspect {
            tab: tab.0.clone(),
            target,
            depth,
            max_bytes,
        };
        match self.0.request(op).await? {
            Reply::Inspected(inspected) => Ok(*inspected),
            other => Err(unexpected(other)),
        }
    }

    /// Checks the page and its frames for elements without an accessible
    /// name. Without findings, only a `complete` report says that the rules
    /// found nothing wrong, and they cover a part of accessibility. A service
    /// from before the check answers [`ErrorCode::BadRequest`]; ask
    /// [`Client::workspace_capabilities`] for `accessibility` to tell.
    pub async fn accessibility(self, tab: &Tab) -> Result<AccessibilityReport> {
        let op = Op::CheckAccessibility { tab: tab.0.clone() };
        match self.0.request(op).await? {
            Reply::Accessibility(report) => Ok(*report),
            other => Err(unexpected(other)),
        }
    }

    /// Console messages and uncaught exceptions at `min_level` or above
    /// (all when `None`), oldest first. Message text is page text.
    pub async fn console(self, tab: &Tab, min_level: Option<Level>) -> Result<ConsoleLog> {
        match self
            .0
            .request(Op::Console {
                tab: tab.0.clone(),
                min_level,
            })
            .await?
        {
            Reply::Console(log) => Ok(log),
            other => Err(unexpected(other)),
        }
    }

    /// Requests the tab made, in the order they started; see
    /// [`NetworkFilter`].
    pub async fn network(self, tab: &Tab, filter: NetworkFilter<'_>) -> Result<NetworkLog> {
        match self
            .0
            .request(Op::Network {
                tab: tab.0.clone(),
                url_contains: filter.url_contains.map(str::to_owned),
                failed_only: filter.failed_only,
                since: filter.since.map(str::to_owned),
            })
            .await?
        {
            Reply::Network(log) => filter.apply(log),
            other => Err(unexpected(other)),
        }
    }

    /// Messages of the WebSocket or event stream `request` (an id from
    /// [`Self::network`]), with credentials as [`REDACTED`](crate::REDACTED).
    /// Chromium only: other engines answer
    /// [`ErrorCode::Unsupported`](crate::ErrorCode::Unsupported).
    pub async fn network_messages(
        self,
        tab: &Tab,
        request: &str,
        filter: MessageFilter<'_>,
    ) -> Result<NetworkMessages> {
        match self
            .0
            .request(Op::NetworkMessages {
                tab: tab.0.clone(),
                request: request.to_owned(),
                since: filter.since.map(str::to_owned),
                limit: filter.limit,
                max_bytes: filter.max_bytes,
            })
            .await?
        {
            Reply::NetworkMessages(messages) => Ok(messages),
            other => Err(unexpected(other)),
        }
    }

    /// The body of `request` (an id from [`Self::network`]), at most
    /// `max_bytes` of it; `None` uses the service's default.
    pub async fn response_body(
        self,
        tab: &Tab,
        request: &str,
        max_bytes: Option<u64>,
    ) -> Result<ResponseBody> {
        match self
            .0
            .request(Op::ResponseBody {
                tab: tab.0.clone(),
                request: request.to_owned(),
                max_bytes,
            })
            .await?
        {
            Reply::ResponseBody(body) => Ok(body),
            other => Err(unexpected(other)),
        }
    }

    /// What `request` (an id from [`Self::network`]) sent and got back,
    /// redirects included, with credentials as [`REDACTED`](crate::REDACTED).
    /// Each request body is cut to `max_bytes`; `None` uses the service's
    /// default. Chromium only: other engines answer
    /// [`ErrorCode::Unsupported`](crate::ErrorCode::Unsupported).
    pub async fn request_details(
        self,
        tab: &Tab,
        request: &str,
        max_bytes: Option<u64>,
    ) -> Result<RequestDetails> {
        match self
            .0
            .request(Op::RequestDetails {
                tab: tab.0.clone(),
                request: request.to_owned(),
                max_bytes,
            })
            .await?
        {
            Reply::RequestDetails(details) => Ok(*details),
            other => Err(unexpected(other)),
        }
    }

    /// The scripts of the tab's page: the list, the places that match
    /// `query.search`, or the source of `query.script`, with credentials as
    /// [`REDACTED`](crate::REDACTED). Chromium only: other engines answer
    /// [`ErrorCode::Unsupported`](crate::ErrorCode::Unsupported).
    pub async fn scripts(self, tab: &Tab, query: ScriptsQuery) -> Result<PageScripts> {
        let tab = tab.0.clone();
        match self.0.request(Op::Scripts { tab, query }).await? {
            Reply::Scripts(scripts) => Ok(*scripts),
            other => Err(unexpected(other)),
        }
    }

    /// A read-only structural summary of the calling session's evidence for
    /// the current origin of `tab`. Chromium supports this read.
    pub async fn site_brief(self, tab: &Tab) -> Result<SiteBrief> {
        match self.0.request(Op::SiteBrief { tab: tab.0.clone() }).await? {
            Reply::SiteBrief(brief) => Ok(*brief),
            other => Err(unexpected(other)),
        }
    }
}

impl NetworkFilter<'_> {
    /// What the service leaves to the client: the type and the method, which
    /// need no more than the reply, and a service too old for `since`.
    fn apply(&self, mut log: NetworkLog) -> Result<NetworkLog> {
        if self.since.is_some() && log.cursor.is_none() {
            return Err(Error::Service(ErrorBody {
                code: ErrorCode::Unsupported,
                message:
                    "the running service is older than since and listed all requests; restart it"
                        .into(),
            }));
        }
        let is = |asked: Option<&str>, shown: &str| {
            asked.is_none_or(|asked| asked.eq_ignore_ascii_case(shown))
        };
        log.requests
            .retain(|r| is(self.resource_type, &r.resource_type) && is(self.method, &r.method));
        Ok(log)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A service from before `since` ignores it and lists everything.
    #[test]
    fn an_older_service_never_passes_for_one_that_knows_since() {
        let old = r#"{"requests":[
            {"id":"1","method":"GET","url":"http://a/","resource_type":"Document"},
            {"id":"2","method":"POST","url":"http://a/b","resource_type":"Fetch"}]}"#;
        let log = || serde_json::from_str::<NetworkLog>(old).unwrap();
        let since = NetworkFilter {
            since: Some("1.2.3.4"),
            ..Default::default()
        };
        let refused = since.apply(log()).unwrap_err();
        assert_eq!(refused.code(), Some(ErrorCode::Unsupported));
        let posts = NetworkFilter {
            resource_type: Some("fetch"),
            method: Some("post"),
            ..Default::default()
        };
        let posts = posts.apply(log()).unwrap().requests;
        assert_eq!((posts.len(), &*posts[0].id), (1, "2"));
    }
}
