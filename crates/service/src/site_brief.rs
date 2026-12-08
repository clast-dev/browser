//! A projection of existing recordings. Keep raw traffic and script text
//! inside the service, and send only bounded structural evidence.

mod shape;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use clast_browser_engine::{BodyContent, Capability, Context, Engine, ScriptQuery, TabId};
use clast_browser_protocol::{
    BriefAction, BriefElement, BriefEndpoint, BriefGap as Gap, BriefSource, ElementPlace,
    ErrorBody, ErrorCode, Event, FindBy, Inspected, Reply, SiteBrief, Target, WorkflowReport,
    WorkflowStep,
};
use url::{Origin, Url};

use crate::secrets::Redactor;
use crate::{
    Access, Ctx, Service, WorkspaceEntry, canonical_tab, engine_tab, err, forbidden, lock,
};
use shape::{Fields, MAX_BODY, MAX_FIELDS, Names, Payload, Values};

const TABS_HELD: usize = 64;
const MAX_TABS: usize = 8;
const MAX_TAB_PAGES: usize = 24;
const MAX_REQUESTS: usize = 96;
const MAX_ACTIONS: usize = 24;
const MAX_SELECTORS: usize = 16;
const MAX_SELECTOR_BYTES: usize = 80;
const MAX_ENDPOINTS: usize = 48;
const MAX_SCRIPT_PATHS: usize = 32;
const MAX_SCRIPT_BYTES: usize = 256 << 10;
const MAX_URL: usize = 2048;
const READ_TIME: Duration = Duration::from_secs(5);
const SHORT_READ: Duration = Duration::from_millis(300);

#[derive(Default)]
pub(crate) struct Observations {
    tabs: VecDeque<ObservedTab>,
    /// An input reached a registered tab before any open call named its
    /// owner. That tab's first traffic may already mix callers.
    unconfirmed: HashSet<String>,
    dropped: u64,
    /// Invalidates an in-flight brief when a tab left its agent's control.
    scope_changed: u64,
}

#[derive(Clone)]
struct ObservedTab {
    client: String,
    actor: Option<String>,
    mixed: bool,
    pages: VecDeque<Url>,
    pages_omitted: u64,
    selectors: Vec<(String, String)>,
    selectors_omitted: u64,
}

impl ObservedTab {
    fn belongs_to(&self, access: &Access) -> bool {
        match access {
            Access::Agent | Access::Resumed => self.actor.is_none(),
            Access::Paired(grant) => self.actor.as_ref() == Some(grant),
            Access::Host | Access::Owner => false,
        }
    }
}

impl Observations {
    pub(crate) fn opened(&mut self, access: &Access, client: String) {
        let mixed = self.unconfirmed.remove(&client);
        let actor = match access {
            Access::Agent | Access::Resumed => None,
            Access::Paired(grant) => Some(grant.clone()),
            Access::Host | Access::Owner => return,
        };
        if self.tabs.len() == TABS_HELD {
            self.tabs.pop_front();
            self.dropped += 1;
            self.scope_changed += 1;
        }
        self.tabs.push_back(ObservedTab {
            client,
            actor,
            mixed,
            pages: VecDeque::new(),
            pages_omitted: 0,
            selectors: Vec::new(),
            selectors_omitted: 0,
        });
    }

    pub(crate) fn changed(&mut self, access: &Access, client: &str, registered: bool) {
        if !registered {
            return;
        }
        if let Some(tab) = self.tabs.iter_mut().find(|t| t.client == client) {
            if !tab.mixed && !tab.belongs_to(access) {
                tab.mixed = true;
                self.scope_changed += 1;
            }
        } else {
            self.unconfirmed.insert(client.to_owned());
        }
    }

    pub(crate) fn event(&mut self, event: &Event, person: bool) {
        let (client, url) = match event {
            Event::NavigationCommitted { tab, url } | Event::UrlChanged { tab, url } => (tab, url),
            Event::TabClosed { tab } => {
                self.closed(tab);
                return;
            }
            _ => return,
        };
        if person {
            self.changed(&Access::Host, client, true);
            return;
        }
        let Some(tab) = self
            .tabs
            .iter_mut()
            .find(|t| t.client == *client && !t.mixed)
        else {
            return;
        };
        let Some(url) = parse_url(url) else {
            return;
        };
        if tab.pages.back() == Some(&url) {
            return;
        }
        if tab.pages.len() == MAX_TAB_PAGES {
            tab.pages.pop_front();
            tab.pages_omitted += 1;
        }
        tab.pages.push_back(url);
    }

    pub(crate) fn browser_ended(&mut self) {
        self.dropped += self.tabs.len() as u64;
        self.tabs.clear();
        self.unconfirmed.clear();
        self.scope_changed += 1;
    }

    pub(crate) fn closed(&mut self, client: &str) {
        self.unconfirmed.remove(client);
        if let Some(at) = self.tabs.iter().position(|tab| tab.client == client) {
            self.tabs.remove(at);
            self.dropped += 1;
            self.scope_changed += 1;
        }
    }

    pub(crate) fn workflow(
        &mut self,
        client: &str,
        report: &WorkflowReport,
        selectors: Vec<(u32, String)>,
    ) {
        let Some(tab) = self
            .tabs
            .iter_mut()
            .find(|t| t.client == client && !t.mixed)
        else {
            return;
        };
        let Some(url) = report.url.as_deref().and_then(parse_url) else {
            return;
        };
        let origin = url.origin().ascii_serialization();
        for (step, css) in selectors {
            if !report.not_executed.contains(&step)
                && !report.skipped.iter().any(|s| s.step == step)
                && report
                    .failed
                    .as_ref()
                    .is_none_or(|failed| failed.step != step)
            {
                tab.selector(&origin, &css);
            }
        }
    }

    pub(crate) fn inspected(&mut self, access: &Access, client: &str, found: &Inspected) {
        let Some(tab) = self
            .tabs
            .iter_mut()
            .find(|t| t.client == client && !t.mixed && t.belongs_to(access))
        else {
            return;
        };
        if found.place != ElementPlace::Document {
            tab.selectors_omitted += 1;
            return;
        }
        let candidates = found.candidates.iter().filter(|c| !c.generated);
        let selectors = candidates.filter_map(|c| match &c.by {
            FindBy::Id { selector } | FindBy::Class { selector } => Some(selector),
            _ => None,
        });
        for css in found.matched.iter().map(|m| &m.selector).chain(selectors) {
            tab.selector(&found.origin, css);
        }
    }
}

impl ObservedTab {
    fn selector(&mut self, origin: &str, css: &str) {
        if css.is_empty() || css.len() > MAX_SELECTOR_BYTES || origin.len() > MAX_URL {
            self.selectors_omitted += 1;
            return;
        }
        if self
            .selectors
            .iter()
            .any(|(site, existing)| site == origin && existing == css)
        {
            return;
        }
        if self.selectors.len() == MAX_SELECTORS {
            self.selectors.remove(0);
            self.selectors_omitted += 1;
        }
        self.selectors.push((origin.to_owned(), css.to_owned()));
    }
}

pub(crate) fn workflow_selectors(steps: &mut [WorkflowStep]) -> Vec<(u32, String)> {
    (1..)
        .zip(steps)
        .filter_map(|(i, step)| {
            let Target::Selector(css) = crate::saved::target_mut(&mut step.step)? else {
                return None;
            };
            let bounded = if css.len() <= MAX_SELECTOR_BYTES {
                css.clone()
            } else {
                String::new()
            };
            Some((i, bounded))
        })
        .collect()
}

impl<E: Engine> Service<E> {
    pub(super) async fn site_brief(
        &self,
        entry: &Arc<WorkspaceEntry<Ctx<E::Context>>>,
        access: &Access,
        client: &str,
        caps: &[Capability],
    ) -> Result<Reply, ErrorBody> {
        let _active = crate::Active::enter(&self.activity);
        let client = canonical_tab(client);
        let (tabs, scope, omitted) = {
            let observed = lock(&entry.events.brief);
            let mut agent_tabs = observed.tabs.iter().rev().filter(|t| t.belongs_to(access));
            let mut tabs = Vec::new();
            let mut omitted = observed.dropped;
            for tab in &mut agent_tabs {
                if tab.mixed {
                    if tab.client == client {
                        return Err(forbidden(
                            "the selected tab has activity from another caller",
                        ));
                    }
                    omitted += 1;
                } else if tab.client == client {
                    tabs.insert(0, tab.clone());
                } else if tabs.len() < MAX_TABS {
                    tabs.push(tab.clone());
                } else {
                    omitted += 1;
                }
            }
            if tabs.first().is_none_or(|t| t.client != client) {
                return Err(forbidden("choose a tab opened by this session"));
            }
            if tabs.len() > MAX_TABS {
                tabs.pop();
                omitted += 1;
            }
            (tabs, observed.scope_changed, omitted)
        };
        let mut read = Read::new(caps);
        read.gap(Gap::TabsOmitted, omitted);
        let limits = *lock(&self.receipt_limits);
        let Some((ws, anchor)) = crate::live_tab(entry, &client).await else {
            read.gap(Gap::TabUnavailable, 1);
            return Ok(Reply::SiteBrief(Box::new(read.finish(self.nonce.clone()))));
        };
        let anchor_info = read
            .get(ws.tab_info(&anchor), SHORT_READ)
            .await
            .ok_or_else(|| {
                err(
                    ErrorCode::UnknownTab,
                    "the selected tab's current URL is unavailable",
                )
            })?;
        let anchor_url = parse_url(&anchor_info.url).ok_or_else(|| {
            err(
                ErrorCode::BadRequest,
                "site_brief needs an HTTP or HTTPS page",
            )
        })?;
        let origin = anchor_url.origin();
        let epoch = entry.binding.lock().await.epoch;
        for mut observed in tabs {
            let Some(id) = engine_tab(&observed.client, epoch) else {
                read.gap(Gap::TabUnavailable, 1);
                continue;
            };
            if Instant::now() >= read.until {
                read.gap(Gap::TabsOmitted, 1);
                continue;
            }
            let tab = TabId(id);
            let current = if tab == anchor {
                Some(anchor_url.clone())
            } else {
                read.get(ws.tab_info(&tab), SHORT_READ)
                    .await
                    .and_then(|info| parse_url(&info.url))
            };
            let current_here = current.as_ref().is_some_and(|url| url.origin() == origin);
            let guard = read.get(ws.hold_live_tab(&tab), SHORT_READ).await.flatten();
            let scoped = read
                .tab(
                    &*ws,
                    entry,
                    (&tab, &observed),
                    &origin,
                    limits,
                    guard.is_some(),
                )
                .await;
            if scoped {
                read.gap(Gap::PagesOmitted, observed.pages_omitted);
                for url in observed
                    .pages
                    .drain(..)
                    .chain(current)
                    .filter(|url| url.origin() == origin)
                {
                    read.page(url);
                }
                if current_here {
                    read.current(&*ws, &tab, observed, &origin, guard.is_some())
                        .await;
                }
            }
            drop(guard);
        }
        let brief = read.finish(self.nonce.clone());
        if lock(&entry.events.brief).scope_changed != scope {
            return Err(err(
                ErrorCode::Busy,
                "tab ownership changed during the brief; retry",
            ));
        }
        Ok(Reply::SiteBrief(Box::new(brief)))
    }
}

struct Exchange {
    url: Url,
    method: Option<String>,
    status: Option<u16>,
    action: Option<usize>,
    request: Option<Payload>,
    response: Option<Payload>,
}

struct Read<'a> {
    caps: &'a [Capability],
    until: Instant,
    gaps: BTreeMap<Gap, u64>,
    pages: Vec<Url>,
    exchanges: Vec<Exchange>,
    script_paths: Vec<Url>,
    actions: Vec<String>,
    elements: Vec<BriefElement>,
    values: Values,
    known: Vec<Arc<Redactor>>,
}

impl<'a> Read<'a> {
    fn new(caps: &'a [Capability]) -> Self {
        let mut read = Self {
            caps,
            until: Instant::now() + READ_TIME,
            gaps: BTreeMap::new(),
            pages: Vec::new(),
            exchanges: Vec::new(),
            script_paths: Vec::new(),
            actions: Vec::new(),
            elements: Vec::new(),
            values: Values::default(),
            known: Vec::new(),
        };
        for (cap, gap) in [
            (Capability::RequestDetails, Gap::DetailsUnsupported),
            (Capability::Network, Gap::BodiesUnsupported),
            (Capability::Scripts, Gap::ScriptsUnsupported),
            (Capability::Inspect, Gap::SelectorsUnsupported),
        ] {
            read.gap(gap, u64::from(!caps.contains(&cap)));
        }
        read
    }

    fn gap(&mut self, gap: Gap, n: u64) {
        if n != 0 {
            *self.gaps.entry(gap).or_default() += n;
        }
    }

    async fn get<T, E>(
        &self,
        future: impl Future<Output = Result<T, E>>,
        take: Duration,
    ) -> Option<T> {
        let deadline = self.until.min(Instant::now() + take);
        tokio::time::timeout_at(deadline.into(), future)
            .await
            .ok()?
            .ok()
    }

    fn page(&mut self, url: Url) {
        if self.pages.len() < MAX_REQUESTS {
            self.values.url(&url);
            self.pages.push(url);
        } else {
            self.gap(Gap::PagesOmitted, 1);
        }
    }

    async fn tab<C: Context>(
        &mut self,
        ws: &C,
        entry: &WorkspaceEntry<C>,
        (tab, observed): (&TabId, &ObservedTab),
        origin: &Origin,
        limits: crate::receipts::Limits,
        live: bool,
    ) -> bool {
        self.known
            .extend(entry.events.tab_secrets.typed(&observed.client));
        let Some(traffic) = self.get(ws.network_since(tab, None), SHORT_READ).await else {
            self.gap(Gap::TabUnavailable, 1);
            return false;
        };
        let Some(passwords) = self.get(ws.typed_passwords(tab), SHORT_READ).await else {
            self.gap(Gap::TabUnavailable, 1);
            return false;
        };
        self.known
            .extend(entry.events.tab_secrets.known(&observed.client, &passwords));
        self.gap(Gap::RequestsDropped, traffic.dropped);
        self.gap(
            Gap::TrafficMissed,
            u64::from(traffic.recorded.missed_events),
        );

        let mut actions = HashMap::new();
        if let Some(now) = traffic.now {
            let mut points = entry.receipts.points(&observed.client, now.log, limits);
            let skip = points
                .len()
                .saturating_sub(MAX_ACTIONS - self.actions.len());
            self.gap(Gap::ActionsOmitted, skip as u64);
            for (id, mut since) in points.drain(skip..).rev() {
                // Only request starts matter. An older stream that sent a
                // frame does not become a new request after an action.
                since.messages = u64::MAX;
                let Some(after) = self
                    .get(ws.network_since(tab, Some(since)), SHORT_READ)
                    .await
                else {
                    self.gap(Gap::ActionsOmitted, 1);
                    continue;
                };
                let index = self.actions.len();
                self.actions.push(id);
                for r in after.recorded.entries {
                    actions.entry((r.id, r.url, r.method)).or_insert(index);
                }
            }
        }

        let mut seen = Vec::new();
        for r in traffic.recorded.entries {
            let Some(url) = parse_url(&r.url) else {
                self.gap(Gap::RequestsOmitted, 1);
                continue;
            };
            if url.origin() != *origin {
                continue;
            }
            if (r.resource_type == "Document") && r.status.is_some_and(|n| !(300..400).contains(&n))
            {
                self.page(url.clone());
            }
            self.values.url(&url);
            seen.push((r, url));
        }
        let skip = seen
            .len()
            .saturating_sub(MAX_REQUESTS - self.exchanges.len());
        self.gap(Gap::RequestsOmitted, skip as u64);
        for (r, url) in seen.into_iter().skip(skip) {
            if Instant::now() >= self.until {
                self.gap(Gap::RequestsOmitted, 1);
                continue;
            }
            let action = actions
                .get(&(r.id.clone(), r.url.clone(), r.method.clone()))
                .copied();
            let mut exchange = Exchange {
                method: shape::method(&r.method).map(str::to_owned),
                url,
                status: r.status.filter(|s| (100..600).contains(s)),
                action,
                request: None,
                response: None,
            };
            self.gap(Gap::StatusUnavailable, u64::from(exchange.status.is_none()));
            if self.caps.contains(&Capability::RequestDetails) {
                let details = self.get(ws.request_details(tab, &r.id), SHORT_READ).await;
                if let Some(details) = details {
                    let matching = details
                        .steps
                        .into_iter()
                        .find(|s| s.url == r.url && s.method == r.method && s.status == r.status);
                    if let Some(step) = matching {
                        for (name, value) in
                            step.request_headers.iter().chain(&step.response_headers)
                        {
                            self.values.header(name, value);
                        }
                        if let Some(body) = step.body {
                            exchange.request = Payload::sent(
                                crate::traffic::body(body, &step.request_headers),
                                &mut self.values,
                            );
                            self.gap(
                                Gap::RequestBodyUnavailable,
                                u64::from(exchange.request.is_none()),
                            );
                        }
                    } else {
                        self.gap(Gap::RequestDetailsUnavailable, 1);
                    }
                } else {
                    self.gap(Gap::RequestDetailsUnavailable, 1);
                }
            }
            let json_response = r.mime_type.as_deref().is_some_and(|kind| {
                let kind = kind.split(';').next().unwrap_or_default();
                kind.eq_ignore_ascii_case("application/json") || kind.ends_with("+json")
            });
            if json_response && live && self.caps.contains(&Capability::Network) {
                let body = self
                    .get(ws.response_body(tab, &r.id, MAX_BODY), SHORT_READ)
                    .await;
                exchange.response = body
                    .filter(|b| !b.truncated && b.url == r.url)
                    .and_then(|b| {
                        let bytes = match &b.content {
                            BodyContent::Text(text) => text.as_bytes(),
                            BodyContent::Binary(bytes) => bytes,
                        };
                        Payload::json(bytes, &mut self.values)
                    });
                self.gap(
                    Gap::ResponseBodyUnavailable,
                    u64::from(exchange.response.is_none()),
                );
            } else if json_response || matches!(r.resource_type.as_str(), "XHR" | "Fetch") {
                self.gap(Gap::ResponseBodyUnavailable, 1);
            }
            self.exchanges.push(exchange);
        }
        true
    }

    async fn current<C: Context>(
        &mut self,
        ws: &C,
        tab: &TabId,
        observed: ObservedTab,
        origin: &Origin,
        live: bool,
    ) {
        if self.caps.contains(&Capability::Inspect) {
            self.gap(Gap::SelectorsOmitted, observed.selectors_omitted);
            for (_, selector) in observed
                .selectors
                .into_iter()
                .filter(|(site, _)| site == &origin.ascii_serialization())
            {
                if !live {
                    self.gap(Gap::SelectorsUnavailable, 1);
                    continue;
                }
                if self.elements.len() == MAX_SELECTORS {
                    self.gap(Gap::SelectorsOmitted, 1);
                    continue;
                }
                match self
                    .get(
                        ws.live_selector_count(tab, &selector, &origin.ascii_serialization()),
                        SHORT_READ,
                    )
                    .await
                    .flatten()
                {
                    Some(matches) => self.elements.push(BriefElement {
                        tab: observed.client.clone(),
                        selector,
                        matches,
                    }),
                    None => self.gap(Gap::SelectorsUnavailable, 1),
                }
            }
        }
        if !self.caps.contains(&Capability::Scripts) {
            return;
        }
        if !live {
            self.gap(Gap::ScriptSourcesOmitted, 1);
            return;
        }
        let query = ScriptQuery {
            contains: Some("fetch".into()),
            ..Default::default()
        };
        let time = Duration::from_secs(2);
        let until = self.until.min(Instant::now() + time);
        let Some(found) = self.get(ws.scripts(tab, &query, until), time).await else {
            self.gap(Gap::ScriptSourcesOmitted, 1);
            return;
        };
        let Some(base) = parse_url(&found.url).filter(|url| url.origin() == *origin) else {
            self.gap(Gap::ScriptSourcesOmitted, 1);
            return;
        };
        self.gap(Gap::ScriptSourcesOmitted, found.unread as u64);
        let mut bytes = 0;
        for script in found.scripts {
            let Some(source) = script.source else {
                continue;
            };
            bytes += source.len();
            if bytes > MAX_SCRIPT_BYTES {
                self.gap(Gap::ScriptSourcesOmitted, 1);
                continue;
            }
            for literal in fetch_literals(&source) {
                let url = base
                    .join(literal)
                    .ok()
                    .filter(|url| url.origin() == *origin);
                let Some(url) = url else { continue };
                if self.script_paths.len() == MAX_SCRIPT_PATHS {
                    self.gap(Gap::ScriptSourcesOmitted, 1);
                    break;
                }
                self.values.url(&url);
                self.script_paths.push(url);
            }
        }
    }

    fn finish(mut self, nonce: String) -> SiteBrief {
        let credentials = self.values.redactor();
        let known = Redactor::combined(self.known.iter().chain(&credentials).map(Arc::as_ref));
        let mut out = SiteBrief {
            untrusted: true,
            nonce,
            pages: Vec::new(),
            endpoints: Vec::new(),
            actions: Vec::new(),
            elements: Vec::new(),
            gaps: self.gaps,
        };
        let names = Names {
            values: &self.values,
            known: known.as_deref(),
        };
        let paths: BTreeSet<_> = self.pages.iter().map(|url| names.path(url)).collect();
        out.pages.extend(paths);
        let mut grouped = Vec::<Endpoint>::new();
        let mut indexes = HashMap::new();
        let mut action_requests = vec![Vec::new(); self.actions.len()];
        let mut withheld = 0;
        let mut fields_omitted = 0;
        let mut endpoints_omitted = 0;
        let mut unattributed = 0;
        let mut operation_count = 0;
        for exchange in self.exchanges {
            withheld += u64::from(exchange.method.is_none());
            let path = names.path(&exchange.url);
            let operation = exchange
                .request
                .as_ref()
                .and_then(Payload::operation)
                .or_else(|| query_operation(&exchange.url));
            let key = (exchange.method, path, operation);
            let index = match indexes.get(&key) {
                Some(&index) => index,
                None if grouped.len() == MAX_ENDPOINTS => {
                    endpoints_omitted += 1;
                    continue;
                }
                None => {
                    let operation = operation.map(|_| {
                        operation_count += 1;
                        operation_count
                    });
                    let index = grouped.len();
                    grouped.push(Endpoint::new(
                        key.0.clone(),
                        key.1.clone(),
                        operation,
                        BriefSource::Traffic,
                    ));
                    indexes.insert(key, index);
                    index
                }
            };
            let endpoint = &mut grouped[index];
            endpoint.statuses.extend(exchange.status);
            names.parameters(&exchange.url, &mut endpoint.parameters, &mut withheld);
            if let Some(request) = exchange.request {
                endpoint.request.add(&request, &names, &mut withheld);
            }
            if let Some(response) = exchange.response {
                endpoint.response.add(&response, &names, &mut withheld);
            }
            if let Some(action) = exchange.action {
                action_requests[action].push(index as u32);
            } else {
                unattributed += 1;
            }
        }

        let mut seen: BTreeSet<_> = grouped.iter().map(|e| e.path.clone()).collect();
        let script_only =
            self.script_paths
                .into_iter()
                .fold(BTreeMap::<_, Vec<Url>>::new(), |mut all, url| {
                    all.entry(names.path(&url)).or_default().push(url);
                    all
                });
        for (path, urls) in script_only {
            if !seen.insert(path.clone()) {
                continue;
            }
            if grouped.len() == MAX_ENDPOINTS {
                endpoints_omitted += 1;
                continue;
            }
            let mut endpoint = Endpoint::new(None, path, None, BriefSource::Script);
            for url in &urls {
                names.parameters(url, &mut endpoint.parameters, &mut withheld);
            }
            grouped.push(endpoint);
            *out.gaps.entry(Gap::ScriptEndpointsUnexercised).or_default() += 1;
        }
        for endpoint in grouped {
            fields_omitted += endpoint.request.omitted
                + endpoint.response.omitted
                + endpoint.parameters.len().saturating_sub(MAX_FIELDS) as u64;
            out.endpoints.push(endpoint.finish());
        }
        for (id, requests) in self.actions.drain(..).zip(action_requests) {
            if requests.is_empty() {
                continue;
            }
            if names.visible(&id) {
                out.actions.push(BriefAction { id, requests });
            } else {
                withheld += 1;
                unattributed += requests.len() as u64;
            }
        }
        self.elements.retain(|el| {
            let keep = names.selector(&el.selector);
            withheld += u64::from(!keep);
            keep
        });
        out.elements = self.elements;
        for (gap, n) in [
            (Gap::FieldsOmitted, fields_omitted),
            (Gap::EndpointsOmitted, endpoints_omitted),
            (Gap::NamesWithheld, withheld),
            (Gap::UnattributedRequests, unattributed),
            (Gap::NoRecordedActions, u64::from(out.actions.is_empty())),
            (Gap::NoObservedSelectors, u64::from(out.elements.is_empty())),
        ] {
            if n != 0 {
                *out.gaps.entry(gap).or_default() += n;
            }
        }
        out
    }
}

fn query_operation(url: &Url) -> Option<[u8; 32]> {
    let pairs: Vec<_> = url.query_pairs().collect();
    let field = |key| {
        pairs
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, v)| v.as_ref())
    };
    shape::operation(field("query")?, field("operationName"))
}

struct Endpoint {
    method: Option<String>,
    path: String,
    operation: Option<u32>,
    source: BriefSource,
    parameters: BTreeSet<String>,
    statuses: BTreeSet<u16>,
    request: Fields,
    response: Fields,
}

impl Endpoint {
    fn new(
        method: Option<String>,
        path: String,
        operation: Option<u32>,
        source: BriefSource,
    ) -> Self {
        Self {
            method,
            path,
            operation,
            source,
            parameters: BTreeSet::new(),
            statuses: BTreeSet::new(),
            request: Fields::default(),
            response: Fields::default(),
        }
    }

    fn finish(self) -> BriefEndpoint {
        BriefEndpoint {
            method: self.method,
            path: self.path,
            operation: self.operation,
            source: self.source,
            parameters: self.parameters.into_iter().take(MAX_FIELDS).collect(),
            statuses: self.statuses.into_iter().collect(),
            request: self.request.finish(),
            response: self.response.finish(),
        }
    }
}

fn parse_url(raw: &str) -> Option<Url> {
    let url = (raw.len() <= MAX_URL)
        .then(|| Url::parse(raw).ok())
        .flatten()?;
    matches!(url.scheme(), "http" | "https").then_some(url)
}

/// A hint from a literal `fetch` call, including calls inside comments and
/// dead code. Never treat a source location as evidence that a request ran.
fn fetch_literals(source: &str) -> impl Iterator<Item = &str> {
    source.match_indices("fetch").filter_map(|(start, _)| {
        if source[..start]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_alphanumeric() || c == '_')
        {
            return None;
        }
        let value = source[start + "fetch".len()..]
            .trim_start()
            .strip_prefix('(')?
            .trim_start();
        let quote = value.chars().next().filter(|c| matches!(c, '\'' | '"'))?;
        let (literal, rest) = value[1..].split_once(quote)?;
        (literal.len() <= MAX_URL
            && literal.starts_with('/')
            && !literal.starts_with("//")
            && !literal.contains('\\')
            && rest.trim_start().starts_with([',', ')']))
        .then_some(literal)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use clast_browser_sdk::describe_site_brief;
    use serde_json::{Value, json};

    #[test]
    fn site_brief_excludes_activity_that_precedes_confirmed_tab_ownership() {
        let mut observed = Observations::default();
        observed.changed(&Access::Host, "t1", true);
        observed.opened(&Access::Agent, "t1".into());
        assert!(observed.tabs[0].mixed);
        observed.closed("t1");
        assert!(observed.tabs.is_empty());
        assert_eq!(observed.dropped, 1);
    }

    #[test]
    fn site_brief_bounds_fields_endpoints_and_text_and_reports_the_cuts() {
        let caps = [
            Capability::Traffic,
            Capability::Network,
            Capability::RequestDetails,
        ];
        let mut read = Read::new(&caps);
        for i in 0..MAX_REQUESTS {
            let label = format!(
                "long-resource-name-{}{}",
                char::from(b'a' + (i / 26) as u8),
                char::from(b'a' + (i % 26) as u8),
            );
            let body = (b'a'..=b'z')
                .map(|letter| {
                    (
                        format!("long-field-name-{}", char::from(letter)),
                        json!(["body-value"]),
                    )
                })
                .collect::<serde_json::Map<String, Value>>();
            read.exchanges.push(Exchange {
                url: Url::parse(&format!("https://example.test/api/{label}")).unwrap(),
                method: Some("GET".into()),
                status: Some(200),
                action: None,
                request: None,
                response: Some(Payload::Json(Value::Object(body))),
            });
        }
        let brief = read.finish("fixture".into());
        assert_eq!(brief.endpoints.len(), MAX_ENDPOINTS);
        assert_eq!(
            brief.gaps[&Gap::EndpointsOmitted],
            (MAX_REQUESTS - MAX_ENDPOINTS) as u64
        );
        assert!(brief.gaps[&Gap::FieldsOmitted] > 0);
        assert_eq!(brief.gaps[&Gap::ScriptsUnsupported], 1);
        assert!(
            brief
                .endpoints
                .iter()
                .all(|e| e.response.len() == MAX_FIELDS)
        );
        let json = serde_json::to_string(&brief).unwrap();
        let text = describe_site_brief(&brief);
        assert!(json.len() < 128 << 10);
        assert!(text.len() < 9 << 10);
        assert!(
            text.contains("Text limit reached") && text.contains("fields_omitted="),
            "{text}"
        );
        assert!(!text.contains("body-value") && !json.contains("body-value"));
    }

    #[test]
    fn site_brief_masks_value_keys_and_groups_anonymous_graphql_without_literals() {
        let mut read = Read::new(&[Capability::Traffic]);
        let body = json!({
            "map": {"reader@example.test": {"active": true}, "quietperson": {"active": false}},
            "someLabel": r"ordinary\u002dvalue-canary"
        });
        let url = Url::parse(
            "https://example.test/api/accounts/blueboat?blueboat=1&safeName=1&ordinary-value-canary=1",
        )
        .unwrap();
        read.values.url(&url);
        let response = Payload::json(body.to_string().as_bytes(), &mut read.values);
        read.exchanges.push(Exchange {
            url,
            method: Some("GET".into()),
            status: Some(200),
            action: None,
            request: None,
            response,
        });
        let brief = read.finish("fixture".into());
        assert_eq!(brief.endpoints[0].parameters, ["safeName", "{key}"]);
        let json = serde_json::to_string(&brief).unwrap();
        assert!(json.contains("map.{key}.active"), "{json}");
        for hidden in [
            "blueboat",
            "ordinary-value-canary",
            "reader@example.test",
            "quietperson",
        ] {
            assert!(!json.contains(hidden), "{json}");
        }
        let literal_one =
            shape::operation(r#"{ list(id: 1, name: "secret", note: "") { id } }"#, None).unwrap();
        let literal_two = shape::operation(
            r#"{ list(id: 222, name: "a different value", note: "") { id } }"#,
            None,
        )
        .unwrap();
        let different = shape::operation("{ distinct { id } }", None).unwrap();
        assert_eq!(literal_one, literal_two);
        assert_ne!(literal_one, different);
    }
}
