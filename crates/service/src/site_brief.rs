//! A projection of existing recordings. Keep raw traffic and script text
//! inside the service, and send only bounded structural evidence.

mod shape;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};
use std::{borrow::Cow, cmp::Reverse};

use clast_browser_engine::{
    BodyContent, BriefRequest, Capability, Context, Engine, NetworkRequest, ScriptQuery, TabId,
    TrafficPoint,
};
use clast_browser_protocol::{
    BriefAction, BriefElement, BriefEndpoint, BriefGap as Gap, BriefSource, ElementPlace,
    ErrorBody, ErrorCode, Event, FindBy, Inspected, Op, Reply, SiteBrief, Target, WorkflowReport,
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
const MAX_URL: usize = 8 << 10;
const MAX_SCHEMA_BYTES: usize = 64 << 10;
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
    current_origin: Option<Origin>,
    pages_omitted: u64,
    actions: VecDeque<ActionPoint>,
    actions_omitted: u64,
    selectors: Vec<(String, String)>,
    selectors_omitted: u64,
}

#[derive(Clone)]
struct ActionPoint {
    point: TrafficPoint,
    kind: &'static str,
    id: Option<String>,
    origin: Option<Origin>,
}

pub(super) fn action_kind(op: &Op) -> Option<&'static str> {
    Some(match op {
        Op::OpenTab { .. } => "open",
        Op::CloseTab { .. } => "close",
        Op::Navigate { .. } => "navigate",
        Op::Back { .. } => "back",
        Op::Forward { .. } => "forward",
        Op::Reload { .. } => "reload",
        Op::Stop { .. } => "stop",
        Op::Click { .. } => "click",
        Op::Type { .. } => "type",
        Op::Press { .. } => "press",
        Op::Fill { .. } => "fill",
        Op::FillLogin { .. } => "fill_login",
        Op::SelectOption { .. } => "select_option",
        Op::Paste { .. } => "paste",
        Op::Upload { .. } => "upload",
        Op::Pointer { .. } => "pointer",
        Op::AnswerDialog { .. } => "answer_dialog",
        Op::KeyDown { .. } => "key_down",
        Op::KeyUp { .. } => "key_up",
        Op::PickStart { .. } => "pick_start",
        Op::PickCancel { .. } => "pick_cancel",
        Op::Workflow { .. } | Op::RunSaved { .. } => "workflow",
        Op::Takeover { .. } => "takeover",
        Op::HandBack { .. } => "hand_back",
        Op::Drive { .. } => "drive",
        Op::DriveEnd { .. } => "drive_end",
        Op::SelectTab { .. } => "select_tab",
        _ => return None,
    })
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
    pub(crate) fn opened(&mut self, access: &Access, client: String, origin: Option<Origin>) {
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
            current_origin: origin,
            pages_omitted: 0,
            actions: VecDeque::new(),
            actions_omitted: 0,
            selectors: Vec::new(),
            selectors_omitted: 0,
        });
    }

    pub(super) fn action(
        &mut self,
        client: &str,
        kind: &'static str,
        id: Option<&str>,
        point: Option<TrafficPoint>,
    ) {
        let Some(tab) = self
            .tabs
            .iter_mut()
            .find(|t| t.client == client && !t.mixed)
        else {
            return;
        };
        let Some(point) = point else {
            tab.actions_omitted += 1;
            return;
        };
        if tab.actions.len() == MAX_ACTIONS {
            tab.actions.pop_front();
            tab.actions_omitted += 1;
        }
        tab.actions.push_back(ActionPoint {
            point,
            kind,
            id: id.map(str::to_owned),
            origin: tab.current_origin.clone(),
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
        let url = parse_url(url);
        tab.current_origin = url.as_ref().map(Url::origin);
        let Some(url) = url else {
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
            FindBy::Id { selector } | FindBy::Class { selector } | FindBy::TestId { selector } => {
                Some(selector)
            }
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
        read.site = Some(origin.clone());
        let epoch = entry.binding.lock().await.epoch;
        let mut candidates = Vec::new();
        let mut live_tabs = Vec::new();
        for observed in tabs {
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
            if let Some(traffic) = read.tab(&*ws, entry, &tab, &observed).await {
                read.gap(Gap::PagesOmitted, observed.pages_omitted);
                for url in observed
                    .pages
                    .iter()
                    .cloned()
                    .chain(current)
                    .filter(|url| url.origin() == origin)
                {
                    read.page(url);
                }
                let i = live_tabs.len();
                read.candidates(traffic, &observed, i, &anchor_url, &mut candidates);
                candidates.sort_by_key(|r| (r.priority, r.tab, Reverse(r.number)));
                read.gap(
                    Gap::RequestsOmitted,
                    candidates.len().saturating_sub(MAX_REQUESTS) as u64,
                );
                candidates.truncate(MAX_REQUESTS);
                let guard = read.get(ws.hold_live_tab(&tab), SHORT_READ).await.flatten();
                live_tabs.push((tab, guard, observed, current_here));
            }
        }
        for candidate in &candidates {
            read.values.watch_path(&candidate.url);
        }
        for url in &read.pages {
            read.values.url(url);
        }
        for candidate in &candidates {
            read.values.url(&candidate.url);
        }
        for candidate in candidates {
            let (tab, guard, _, _) = &live_tabs[candidate.tab];
            read.exchange(&*ws, tab, candidate, guard.is_some()).await;
        }
        for (tab, guard, observed, current_here) in live_tabs {
            if current_here {
                read.current(&*ws, &tab, &observed, &origin, guard.is_some())
                    .await;
            }
            read.known
                .extend(entry.events.tab_secrets.typed(&observed.client));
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

struct Candidate {
    tab: usize,
    priority: u8,
    number: u64,
    request: NetworkRequest,
    url: Url,
    action: Option<usize>,
}

struct Read<'a> {
    caps: &'a [Capability],
    until: Instant,
    gaps: BTreeMap<Gap, u64>,
    pages: Vec<Url>,
    exchanges: Vec<Exchange>,
    script_paths: Vec<Url>,
    actions: Vec<ActionPoint>,
    elements: Vec<BriefElement>,
    values: Values,
    known: Vec<Arc<Redactor>>,
    site: Option<Origin>,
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
            site: None,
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
        let now = Instant::now();
        if now >= self.until {
            return None;
        }
        let deadline = self.until.min(now + take);
        tokio::time::timeout_at(deadline.into(), future)
            .await
            .ok()?
            .ok()
    }

    fn page(&mut self, url: Url) {
        if self.pages.contains(&url) {
            return;
        }
        if self.pages.len() < MAX_REQUESTS {
            self.values.watch_path(&url);
            self.pages.push(url);
        } else {
            self.gap(Gap::PagesOmitted, 1);
        }
    }

    async fn tab<C: Context>(
        &mut self,
        ws: &C,
        entry: &WorkspaceEntry<C>,
        tab: &TabId,
        observed: &ObservedTab,
    ) -> Option<clast_browser_engine::BriefTraffic> {
        self.known
            .extend(entry.events.tab_secrets.typed(&observed.client));
        let Some(traffic) = self
            .get(ws.brief_traffic(tab, crate::redact::is_secret), SHORT_READ)
            .await
        else {
            self.gap(Gap::TabUnavailable, 1);
            return None;
        };
        let Some(passwords) = self.get(ws.typed_passwords(tab), SHORT_READ).await else {
            self.gap(Gap::TabUnavailable, 1);
            return None;
        };
        self.known
            .extend(entry.events.tab_secrets.known(&observed.client, &passwords));
        self.gap(Gap::RequestsDropped, traffic.dropped);
        self.gap(Gap::TrafficMissed, u64::from(traffic.missed_events));
        Some(traffic)
    }

    fn candidates(
        &mut self,
        mut traffic: clast_browser_engine::BriefTraffic,
        observed: &ObservedTab,
        tab: usize,
        anchor: &Url,
        out: &mut Vec<Candidate>,
    ) {
        let first = self.actions.len();
        self.actions.extend(
            observed
                .actions
                .iter()
                .filter(|action| action.point.log == traffic.now.log)
                .cloned(),
        );
        self.actions[first..].sort_by_key(|action| action.point.requests);
        let last = self.actions.len();
        self.gap(
            Gap::ActionsOmitted,
            observed.actions_omitted + (observed.actions.len() - (last - first)) as u64,
        );

        let origin = anchor.origin();
        for entry in traffic.entries {
            let r = &entry.request;
            let resource = r.resource_type.as_str();
            let excluded = match resource {
                "Document" | "XHR" | "Fetch" | "EventSource" | "WebSocket" => None,
                "Script" | "Stylesheet" | "Image" | "Font" | "Media" | "Manifest" => {
                    Some(Gap::StaticResourcesExcluded)
                }
                _ => Some(Gap::OtherResourcesExcluded),
            };
            let destination = parse_endpoint_url(&r.url);
            let document = resource == "Document";
            let at_origin = destination
                .as_ref()
                .is_some_and(|url| url.origin() == origin);
            let Some(here) = request_here(&entry, &origin, at_origin) else {
                if excluded.is_none() {
                    self.gap(Gap::RequestOriginUnavailable, 1);
                }
                continue;
            };
            if !here {
                continue;
            }
            if let Some(headers) = traffic.credential_headers.remove(&r.id) {
                for (name, value) in headers {
                    self.values.header(&name, &value);
                }
            }
            if let Some(url) = &destination {
                self.values.url_credentials(url);
            }
            if let Some(gap) = excluded {
                self.gap(gap, 1);
                continue;
            }
            let Some(url) = destination else {
                self.gap(Gap::RequestsOmitted, 1);
                continue;
            };
            if document
                && at_origin
                && entry.main_frame
                && r.status.is_some_and(|n| !(300..400).contains(&n))
            {
                self.page(url.clone());
            }
            let matching = self.actions[first..last]
                .partition_point(|action| action.point.requests < entry.number);
            out.push(Candidate {
                tab,
                priority: if at_origin {
                    0
                } else if same_site(anchor, &url) {
                    1
                } else {
                    2
                },
                number: entry.number,
                request: entry.request,
                url,
                action: matching.checked_sub(1).map(|i| first + i),
            });
        }
    }

    async fn exchange<C: Context>(
        &mut self,
        ws: &C,
        tab: &TabId,
        candidate: Candidate,
        live: bool,
    ) {
        let Candidate {
            request: r,
            url,
            action,
            ..
        } = candidate;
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

    async fn current<C: Context>(
        &mut self,
        ws: &C,
        tab: &TabId,
        observed: &ObservedTab,
        origin: &Origin,
        live: bool,
    ) {
        if self.caps.contains(&Capability::Inspect) {
            self.gap(Gap::SelectorsOmitted, observed.selectors_omitted);
            for (_, selector) in observed
                .selectors
                .iter()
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
                        ws.live_selector_count(tab, selector, &origin.ascii_serialization()),
                        SHORT_READ,
                    )
                    .await
                    .flatten()
                {
                    Some(matches) => self.elements.push(BriefElement {
                        tab: observed.client.clone(),
                        selector: selector.clone(),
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
                    .join(&literal)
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
        let paths: BTreeSet<_> = self.pages.iter().map(|url| names.path(url, 0)).collect();
        out.pages.extend(paths);
        let inferred = inferred_segments(&self.exchanges, &names);
        let mut grouped = Vec::<Endpoint>::new();
        let mut indexes = HashMap::new();
        let mut action_requests = vec![Vec::new(); self.actions.len()];
        let mut withheld = 0;
        let mut fields_omitted = 0;
        let mut endpoints_omitted = 0;
        let mut unattributed = 0;
        let mut operation_count = 0;
        for (exchange, inferred) in self.exchanges.into_iter().zip(inferred) {
            withheld += u64::from(exchange.method.is_none());
            let path = names.path(&exchange.url, inferred);
            let origin = exchange.url.origin();
            let operation = exchange
                .request
                .as_ref()
                .and_then(Payload::operation)
                .or_else(|| query_operation(&exchange.url));
            let key = (
                origin,
                exchange.method,
                path,
                operation.as_ref().map(|op| op.key),
            );
            let index = match indexes.get(&key) {
                Some(&index) => index,
                None if grouped.len() == MAX_ENDPOINTS => {
                    endpoints_omitted += 1;
                    continue;
                }
                None => {
                    let index = grouped.len();
                    let mut endpoint =
                        Endpoint::new(key.1.clone(), key.2.clone(), BriefSource::Traffic);
                    if self.site.as_ref().is_some_and(|site| site != &key.0) {
                        let origin = key.0.ascii_serialization();
                        let show = names.visible(&origin)
                            && exchange
                                .url
                                .host_str()
                                .is_some_and(|host| names.visible(host));
                        withheld += u64::from(!show);
                        endpoint.origin = Some(if show { origin } else { "[redacted]".into() });
                    }
                    if let Some(operation) = operation {
                        operation_count += 1;
                        endpoint.operation = Some(operation_count);
                        endpoint.operation_name = operation.name.filter(|name| {
                            let keep = names.safe(name);
                            withheld += u64::from(!keep);
                            keep
                        });
                    }
                    grouped.push(endpoint);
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

        let mut seen: BTreeSet<_> = grouped
            .iter()
            .filter(|e| e.origin.is_none())
            .map(|e| e.path.clone())
            .collect();
        let script_only =
            self.script_paths
                .into_iter()
                .fold(BTreeMap::<_, Vec<Url>>::new(), |mut all, url| {
                    all.entry(names.path(&url, 0)).or_default().push(url);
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
            let mut endpoint = Endpoint::new(None, path, BriefSource::Script);
            for url in &urls {
                names.parameters(url, &mut endpoint.parameters, &mut withheld);
            }
            grouped.push(endpoint);
            *out.gaps.entry(Gap::ScriptEndpointsUnexercised).or_default() += 1;
        }
        let mut schema_bytes = MAX_SCHEMA_BYTES;
        for mut endpoint in grouped {
            let parameters = endpoint.parameters.len();
            while endpoint.parameters.len() > MAX_FIELDS {
                endpoint.parameters.pop_last();
            }
            endpoint
                .parameters
                .retain(|name| take_bytes(&mut schema_bytes, name.len() + 3));
            fields_omitted += endpoint.request.omitted
                + endpoint.response.omitted
                + (parameters - endpoint.parameters.len()) as u64
                + endpoint.request.limit_bytes(&mut schema_bytes)
                + endpoint.response.limit_bytes(&mut schema_bytes);
            out.endpoints.push(endpoint.finish());
        }
        for (action, requests) in self.actions.drain(..).zip(action_requests) {
            if requests.is_empty() && action.origin != self.site {
                continue;
            }
            if out.actions.len() == MAX_ACTIONS {
                *out.gaps.entry(Gap::ActionsOmitted).or_default() += 1;
                unattributed += requests.len() as u64;
                continue;
            }
            let id = action.id.filter(|id| {
                let keep = names.visible(id);
                withheld += u64::from(!keep);
                keep
            });
            let kind = action.kind.into();
            out.actions.push(BriefAction { kind, id, requests });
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
            (Gap::ValueSampleFull, u64::from(self.values.plain_omitted)),
            (
                Gap::CredentialLimitReached,
                u64::from(self.values.credentials_overflow),
            ),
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

fn query_operation(url: &Url) -> Option<shape::Operation> {
    let pairs: Vec<_> = url.query_pairs().collect();
    let field = |key| {
        pairs
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, v)| v.as_ref())
    };
    shape::operation(field("query")?, field("operationName"))
}

fn inferred_segments(exchanges: &[Exchange], names: &Names) -> Vec<u8> {
    let mut groups = HashMap::<_, Vec<(usize, &str)>>::new();
    for (index, exchange) in exchanges.iter().enumerate() {
        let Some(method) = exchange.method.as_deref() else {
            continue;
        };
        let Some(schema) = exchange.response.as_ref().and_then(Payload::response_shape) else {
            continue;
        };
        let parts: Vec<_> = shape::segments(&exchange.url).collect();
        if parts.len() > shape::MAX_SEGMENTS {
            continue;
        }
        for (slot, &part) in parts.iter().enumerate().skip(1) {
            if part.contains('.') || !names.route_word(part) || !names.route_word(parts[slot - 1]) {
                continue;
            }
            let mut pattern = parts.clone();
            pattern[slot] = "{id}";
            groups
                .entry((exchange.url.origin(), method, schema, slot, pattern))
                .or_default()
                .push((index, part));
        }
    }
    let mut inferred = vec![0; exchanges.len()];
    for ((_, _, _, slot, _), group) in groups {
        if group
            .iter()
            .map(|(_, part)| part)
            .collect::<HashSet<_>>()
            .len()
            >= 3
        {
            for (index, _) in group {
                inferred[index] |= 1 << slot;
            }
        }
    }
    inferred
}

fn request_here(entry: &BriefRequest, site: &Origin, at_origin: bool) -> Option<bool> {
    let request = &entry.request;
    let document = request.resource_type == "Document";
    let from = entry
        .document_url
        .as_deref()
        .and_then(parse_url)
        .map(|url| url.origin() == *site);
    if document
        && at_origin
        && entry.main_frame
        && matches!(request.method.as_str(), "GET" | "HEAD")
    {
        // A top-level navigation loads the site itself. For a submission,
        // only the document that sent the form can establish provenance.
        return Some(true);
    }
    if document && !at_origin && request.method != "POST" {
        return Some(false);
    }
    from
}

fn same_site(anchor: &Url, endpoint: &Url) -> bool {
    let scheme = match endpoint.scheme() {
        "ws" => "http",
        "wss" => "https",
        other => other,
    };
    if anchor.scheme() != scheme {
        return false;
    }
    let (Some(anchor), Some(endpoint)) = (anchor.host_str(), endpoint.host_str()) else {
        return false;
    };
    anchor == endpoint
        || psl::domain_str(anchor).is_some_and(|site| psl::domain_str(endpoint) == Some(site))
}

struct Endpoint {
    method: Option<String>,
    path: String,
    origin: Option<String>,
    operation: Option<u32>,
    operation_name: Option<String>,
    source: BriefSource,
    parameters: BTreeSet<String>,
    statuses: BTreeSet<u16>,
    request: Fields,
    response: Fields,
}

impl Endpoint {
    fn new(method: Option<String>, path: String, source: BriefSource) -> Self {
        Self {
            method,
            path,
            origin: None,
            operation: None,
            operation_name: None,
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
            origin: self.origin,
            operation: self.operation,
            operation_name: self.operation_name,
            source: self.source,
            parameters: self.parameters.into_iter().take(MAX_FIELDS).collect(),
            statuses: self.statuses.into_iter().collect(),
            request: self.request.finish(),
            response: self.response.finish(),
        }
    }
}

pub(super) fn parse_url(raw: &str) -> Option<Url> {
    let url = parse_endpoint_url(raw)?;
    matches!(url.scheme(), "http" | "https").then_some(url)
}

fn parse_endpoint_url(raw: &str) -> Option<Url> {
    let url = (raw.len() <= MAX_URL)
        .then(|| Url::parse(raw).ok())
        .flatten()?;
    matches!(url.scheme(), "http" | "https" | "ws" | "wss").then_some(url)
}

fn take_bytes(remaining: &mut usize, bytes: usize) -> bool {
    let Some(left) = remaining.checked_sub(bytes) else {
        return false;
    };
    *remaining = left;
    true
}

/// A hint from a literal `fetch` call, including calls inside comments and
/// dead code. Never treat a source location as evidence that a request ran.
fn fetch_literals(source: &str) -> impl Iterator<Item = Cow<'_, str>> {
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
        let quote = value
            .chars()
            .next()
            .filter(|c| matches!(c, '\'' | '"' | '`'))?;
        let (literal, rest) = value[1..].split_once(quote)?;
        if !(literal.len() <= MAX_URL
            && literal.starts_with('/')
            && !literal.starts_with("//")
            && !literal.contains('\\')
            && rest.trim_start().starts_with([',', ')']))
        {
            return None;
        }
        if quote == '`' && literal.contains("${") {
            template_path(literal).map(Cow::Owned)
        } else {
            Some(Cow::Borrowed(literal))
        }
    })
}

fn template_path(mut literal: &str) -> Option<String> {
    let mut url = String::new();
    while let Some((prefix, expression)) = literal.split_once("${") {
        let (name, rest) = expression.split_once('}')?;
        if name.is_empty()
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.'))
        {
            return None;
        }
        url.push_str(prefix);
        url.push_str("{id}");
        literal = rest;
    }
    url.push_str(literal);
    Some(url)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clast_browser_sdk::describe_site_brief;
    use serde_json::{Value, json};

    #[test]
    fn site_brief_keeps_record_names_that_match_values() {
        let url = Url::parse("https://example.test/items?sort=price&order=sort").unwrap();
        let mut values = Values::default();
        values.url(&url);
        let payload = Payload::json(br#"{"price":"sale","currency":"USD"}"#, &mut values).unwrap();
        let names = Names {
            values: &values,
            known: None,
        };
        let mut withheld = 0;
        let mut query = BTreeSet::new();
        names.parameters(&url, &mut query, &mut withheld);
        let mut fields = Fields::default();
        fields.add(&payload, &names, &mut withheld);
        assert!(fields.finish().iter().any(|field| field.field == "price"));
        assert_eq!(query, BTreeSet::from(["order".into(), "sort".into()]));
        assert_eq!(withheld, 0);
    }

    #[test]
    fn site_brief_preserves_names_after_plain_values_fill_and_reads_large_bodies() {
        let mut values = Values::default();
        for i in 0..5_000 {
            values.add(&format!("value-{i}"));
        }
        let body = serde_json::to_string(
            &(0..70)
                .map(|field| (format!("field{field}"), "x".repeat(3100)))
                .collect::<BTreeMap<_, _>>(),
        )
        .unwrap();
        let payload = Payload::sent(
            clast_browser_protocol::RequestBody {
                text: Some(body),
                ..Default::default()
            },
            &mut values,
        );
        let names = Names {
            values: &values,
            known: None,
        };
        assert!(names.visible("field1"));
        let mut fields = Fields::default();
        fields.add(&payload.expect("body under 256 KiB"), &names, &mut 0);
        assert_eq!(fields.finish().len(), 64);
    }

    #[test]
    fn site_brief_keeps_digit_bearing_field_names() {
        let mut values = Values::default();
        let payload = Payload::json(
            br#"{"address1":"street","oauth2":true,"utf8":1}"#,
            &mut values,
        )
        .unwrap();
        let names = Names {
            values: &values,
            known: None,
        };
        let mut fields = Fields::default();
        fields.add(&payload, &names, &mut 0);
        let fields: Vec<_> = fields
            .finish()
            .into_iter()
            .map(|field| field.field)
            .collect();
        assert_eq!(fields, ["address1", "oauth2", "utf8"]);
    }

    #[test]
    fn site_brief_names_graphql_operations() {
        let mut read = Read::new(&[Capability::Traffic]);
        let body =
            br#"{"operationName":"ItemDetails","query":"query ItemDetails { item { id } }"}"#;
        let request = Payload::json(body, &mut read.values);
        read.exchanges.push(Exchange {
            url: Url::parse("https://example.test/graphql").unwrap(),
            method: Some("POST".into()),
            status: Some(200),
            action: None,
            request,
            response: None,
        });
        let brief = read.finish("fixture".into());
        assert!(describe_site_brief(&brief).contains("ItemDetails"));
        let query =
            "# Public item details\nquery # operation name follows\n ItemDetails { item { id } }";
        assert_eq!(
            shape::operation(query, None).unwrap().name.as_deref(),
            Some("ItemDetails")
        );
        let persisted = br#"{"operationName":"ItemDetails","extensions":{"persistedQuery":{"sha256Hash":"body-value"}}}"#;
        assert_eq!(
            Payload::json(persisted, &mut Values::default())
                .unwrap()
                .operation()
                .unwrap()
                .name
                .as_deref(),
            Some("ItemDetails")
        );
    }

    #[test]
    fn site_brief_excludes_activity_that_precedes_confirmed_tab_ownership() {
        let mut observed = Observations::default();
        observed.changed(&Access::Host, "t1", true);
        observed.opened(&Access::Agent, "t1".into(), None);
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
            let body = (0..40)
                .map(|n| (format!("long-field-name-{n:02}"), json!(["body-value"])))
                .collect::<serde_json::Map<String, Value>>();
            read.exchanges.push(Exchange {
                url: Url::parse(&format!("https://example.test/{label}")).unwrap(),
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
        assert_eq!(brief.endpoints[0].response.len(), MAX_FIELDS);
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
    fn site_brief_keeps_route_words_and_requires_matching_shapes_to_infer_ids() {
        let mut read = Read::new(&[Capability::Traffic]);
        for (path, body) in [
            ("/api/v1/crates/serde/owners", json!({"owners": []})),
            ("/api/v1/crates/serde/downloads", json!({"downloads": []})),
            ("/w/api.php", json!({"result": 1})),
            ("/w/load.php", json!({"result": 1})),
            ("/catalog/red/guides", json!({"guides": ["book"]})),
            ("/catalog/green/guides", json!({"guides": ["journal"]})),
            ("/catalog/blue/guides", json!({"guides": ["manual"]})),
            (
                "/catalog/public/guides",
                json!({"guides": [{"edition": 1}]}),
            ),
        ] {
            let url = Url::parse(&format!("https://example.test{path}")).unwrap();
            read.exchanges.push(Exchange {
                url,
                method: Some("GET".into()),
                status: Some(200),
                action: None,
                request: None,
                response: Some(Payload::Json(body)),
            });
        }
        read.values.add("serde");
        let brief = read.finish("fixture".into());
        let paths: Vec<_> = brief
            .endpoints
            .iter()
            .map(|endpoint| endpoint.path.as_str())
            .collect();
        assert_eq!(
            paths,
            [
                "/api/v1/crates/{id}/owners",
                "/api/v1/crates/{id}/downloads",
                "/w/api.php",
                "/w/load.php",
                "/catalog/{id}/guides",
                "/catalog/public/guides",
            ]
        );
    }

    #[test]
    fn site_brief_checks_the_requesting_document_and_ranks_same_site_first() {
        let anchor = Url::parse("https://docs.example.co.uk/").unwrap();
        let site = anchor.origin();
        let request =
            |resource: &str, method: &str, document: Option<&str>, main_frame| BriefRequest {
                request: NetworkRequest {
                    id: "request".into(),
                    method: method.into(),
                    url: "https://api.example.co.uk/api".into(),
                    resource_type: resource.into(),
                    status: Some(200),
                    mime_type: None,
                    failure: None,
                    script: None,
                    messages: None,
                },
                number: 1,
                document_url: document.map(str::to_owned),
                main_frame,
            };
        let here = Some("https://docs.example.co.uk/page");
        let other = Some("https://different.co.uk/");
        for kind in ["XHR", "Fetch", "EventSource", "WebSocket"] {
            assert_eq!(
                request_here(&request(kind, "GET", here, false), &site, false),
                Some(true)
            );
            assert_eq!(
                request_here(&request(kind, "GET", other, false), &site, true),
                Some(false)
            );
            assert_eq!(
                request_here(&request(kind, "GET", None, false), &site, true),
                None
            );
        }
        assert_eq!(
            request_here(&request("Document", "POST", here, true), &site, false),
            Some(true)
        );
        assert_eq!(
            request_here(&request("Document", "POST", other, true), &site, true),
            Some(false)
        );
        assert_eq!(
            request_here(&request("Document", "GET", None, true), &site, true),
            Some(true)
        );
        for (url, expected) in [
            ("https://api.example.co.uk:8873/", true),
            ("wss://api.example.co.uk/socket", true),
            ("https://different.co.uk/", false),
            ("http://api.example.co.uk/", false),
        ] {
            assert_eq!(
                same_site(&anchor, &parse_endpoint_url(url).unwrap()),
                expected
            );
        }
    }

    #[test]
    fn site_brief_keeps_structural_selectors_but_withholds_known_values() {
        let mut values = Values::default();
        values.add("a");
        values.add("customername");
        let known = Redactor::from_values(["typed-password-canary"].into_iter()).unwrap();
        let names = Names {
            values: &values,
            known: Some(&known),
        };
        for selector in [
            "main a",
            "#results > li:nth-of-type(2n + 1)",
            "div + .another",
            "[href]",
            r#"[data-testid="result2"]"#,
        ] {
            assert!(names.selector(selector), "{selector}");
        }
        for selector in [
            r#"a[href="/somewhere"]"#,
            r#"[value="ordinary"]"#,
            r#"[title="ordinary"]"#,
            r#"[data-testid="customername"]"#,
            "#typed-password-canary",
        ] {
            assert!(!names.selector(selector), "{selector}");
        }
    }

    #[test]
    fn site_brief_fails_closed_when_credentials_overflow() {
        let mut values = Values::default();
        for index in 0..10_000 {
            values.header("authorization", &format!("Bearer credential-{index}"));
        }
        let names = Names {
            values: &values,
            known: None,
        };
        let url = Url::parse("https://example.test/api/resource").unwrap();
        assert!(!names.safe("resource"));
        assert_eq!(names.path(&url, 0), "/{id}/{id}");
        assert!(!names.selector("main a"));
    }

    #[test]
    fn site_brief_masks_value_keys_and_groups_anonymous_graphql_without_literals() {
        let mut read = Read::new(&[Capability::Traffic]);
        let body = json!({
            "map": {"reader@example.test": {"active": true}, "quietperson": {"active": false}},
            "dynamic": {"blueboat": {"active": true}, "ordinary-value-canary": {"active": false}},
            "recordId": "blueboat",
            "someLabel": r"ordinary\u002dvalue-canary"
        });
        let url = Url::parse(
            "https://example.test/api/accounts/blueboat?safeName=1&key=query-token-canary",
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
        assert_eq!(brief.endpoints[0].parameters, ["key", "safeName"]);
        assert_eq!(brief.endpoints[0].path, "/api/accounts/{id}");
        let json = serde_json::to_string(&brief).unwrap();
        assert!(json.contains("map.{key}.active"), "{json}");
        assert!(json.contains("dynamic.{key}.active"), "{json}");
        for hidden in [
            "blueboat",
            "ordinary-value-canary",
            "reader@example.test",
            "quietperson",
            "query-token-canary",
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
