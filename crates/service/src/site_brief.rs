//! A projection of existing recordings. Keep raw traffic and script text
//! inside the service, and send only bounded structural evidence.

mod graphql;
mod shape;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};
use std::{borrow::Cow, cmp::Reverse};

use clast_browser_engine::{
    BodyContent, BriefRequest, Capability, Context, DynContext, NetworkRequest, ScriptQuery,
    ShownText, TabId, TrafficPoint,
};
use clast_browser_protocol::{
    BriefAction, BriefElement, BriefEndpoint, BriefGap as Gap, BriefSource, ElementPlace,
    ErrorBody, ErrorCode, Event, FindBy, Inspected, Op, Reply, SiteBrief,
};
use url::{Origin, Url};

use crate::secrets::Redactor;
use crate::{
    Access, Ctx, Service, WorkspaceEntry, canonical_tab, engine_tab, err, forbidden, lock,
};
use shape::{Fields, MAX_BODY, MAX_CREDENTIAL_TEXT, MAX_FIELDS, Names, Payload, Values};

const TABS_HELD: usize = 64;
const MAX_TABS: usize = 8;
const MAX_TAB_PAGES: usize = 24;
const MAX_REQUESTS: usize = 96;
const MAX_ACTIONS: usize = 24;
const MAX_SELECTORS: usize = 16;
pub(super) const MAX_SELECTOR_BYTES: usize = 80;
const MAX_ENDPOINTS: usize = 48;
const MAX_SCRIPT_PATHS: usize = 32;
const MAX_SCRIPT_BYTES: usize = 256 << 10;
const MAX_BODY_BYTES: usize = 3 << 20;
const MAX_URL: usize = 8 << 10;
const MAX_FRAGMENT_BYTES: usize = 64 << 10;
const MAX_SCHEMA_BYTES: usize = 64 << 10;
const READ_TIME: Duration = Duration::from_secs(5);
const FINISH_TIME: Duration = Duration::from_millis(300);
pub(super) const SHORT_READ: Duration = Duration::from_millis(300);

#[derive(Default)]
pub(crate) struct Observations {
    tabs: VecDeque<ObservedTab>,
    scopes: HashMap<String, TabScope>,
    /// Secret workflows are tied to the caller and the tab they ran in.
    workflows: HashMap<(String, Option<String>), RedactionEvidence>,
    /// Credentials in the fragments of each tab's pages, which no request
    /// carries. A mixed tab keeps those from before the transition.
    fragments: HashMap<String, Result<FragmentCredentials, ()>>,
    /// Some navigations were not seen, nor what their fragments held.
    missed_events: bool,
    /// Tabs without an agent scope that are host-owned or received input
    /// before an open call named their owner.
    unconfirmed: HashSet<String>,
    dropped: u64,
    /// Invalidates an in-flight brief when a tab left its agent's control.
    scope_changed: u64,
}

#[derive(Clone, Default)]
struct FragmentCredentials {
    values: HashSet<String>,
    bytes: usize,
}

#[derive(Clone)]
struct ObservedTab {
    client: String,
    pages: VecDeque<Url>,
    current_origin: Option<Origin>,
    pages_omitted: u64,
    actions: VecDeque<ActionPoint>,
    actions_omitted: u64,
    selectors: Vec<(String, String)>,
    selectors_omitted: u64,
}

struct TabScope {
    actor: Option<String>,
    /// Once mixed, only password and fragment evidence from before the
    /// transition may be used.
    before_mix: Option<RedactionEvidence>,
}

type RedactionEvidence = Result<Option<Arc<Redactor>>, ()>;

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
        Op::Navigate { .. } | Op::StartLoad { .. } => "navigate",
        Op::SetViewport { .. } => "set_viewport",
        Op::EmulateMedia { .. } => "emulate_media",
        Op::RunPageScript { .. } => "run_page_script",
        Op::EmulateDevice { .. } => "emulate_device",
        Op::EmulateNetwork { .. } => "emulate_network",
        Op::AddTestSetup { .. } => "add_test_setup",
        Op::RemoveTestSetup { .. } => "remove_test_setup",
        Op::AddRequestRule { .. } => "add_request_rule",
        Op::RemoveRequestRules { .. } => "remove_request_rules",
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
        _ => return None,
    })
}

/// An agent grant, or the workspace's own agent (including resumed sessions).
fn brief_actor(access: &Access) -> Option<Option<&str>> {
    match access {
        Access::Agent | Access::Resumed => Some(None),
        Access::Paired(grant) => Some(Some(grant)),
        Access::Host | Access::Owner | Access::Feature(_) | Access::App(_) | Access::Tab { .. } => {
            None
        }
    }
}

impl TabScope {
    fn belongs_to(&self, access: &Access) -> bool {
        brief_actor(access) == Some(self.actor.as_deref())
    }
}

impl Observations {
    pub(crate) fn opened(&mut self, access: &Access, client: String, origin: Option<Origin>) {
        let mixed = self.unconfirmed.remove(&client);
        let Some(actor) = brief_actor(access) else {
            self.fragments.remove(&client);
            self.unconfirmed.insert(client);
            return;
        };
        self.scopes.insert(
            client.clone(),
            TabScope {
                actor: actor.map(str::to_owned),
                before_mix: mixed.then_some(Ok(None)),
            },
        );
        if self.tabs.len() == TABS_HELD {
            self.tabs.pop_front();
            self.dropped += 1;
            self.scope_changed += 1;
        }
        self.tabs.push_back(ObservedTab {
            client,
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
        let Some(tab) = self.unmixed_tab(client) else {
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

    fn handover(&self, access: &Access, client: &str) -> bool {
        self.scopes
            .get(client)
            .is_some_and(|scope| scope.before_mix.is_none() && !scope.belongs_to(access))
    }

    fn changed(&mut self, access: &Access, client: &str, before_mix: RedactionEvidence) {
        if let Some(scope) = self.scopes.get_mut(client) {
            if scope.before_mix.is_none() && !scope.belongs_to(access) {
                scope.before_mix = Some(before_mix);
                self.scope_changed += 1;
            }
        } else {
            self.fragments.remove(client);
            self.unconfirmed.insert(client.to_owned());
        }
    }

    fn unmixed_tab(&mut self, client: &str) -> Option<&mut ObservedTab> {
        if self.scopes.get(client)?.before_mix.is_some() {
            return None;
        }
        self.tabs.iter_mut().find(|tab| tab.client == client)
    }

    pub(crate) fn event(&mut self, event: &Event, person: bool) {
        let (client, url) = match event {
            Event::NavigationCommitted { tab, url } | Event::UrlChanged { tab, url } => (tab, url),
            Event::Lagged { .. } => {
                self.missed_events = true;
                return;
            }
            _ => return,
        };
        if person {
            self.changed(&Access::Host, client, Err(()));
            return;
        }
        if self.unconfirmed.contains(client)
            || self
                .scopes
                .get(client)
                .is_some_and(|s| s.before_mix.is_some())
        {
            return;
        }
        let parsed = parse_url(url);
        if let Some(fragment) = parsed.as_ref().and_then(Url::fragment) {
            // The first commit can arrive before the open call sets the scope.
            self.keep_fragment(client, fragment);
        } else if url.len() > MAX_URL && (url.starts_with("http:") || url.starts_with("https:")) {
            // The engine cuts a long URL: in its fragment, or before one.
            self.fragments.insert(client.clone(), Err(()));
        }
        let Some(tab) = self.unmixed_tab(client) else {
            return;
        };
        tab.current_origin = parsed.as_ref().map(Url::origin);
        let Some(url) = parsed else {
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

    fn keep_fragment(&mut self, client: &str, fragment: &str) {
        shape::fragment_credentials(fragment, |value| {
            let evidence = self
                .fragments
                .entry(client.to_owned())
                .or_insert_with(|| Ok(FragmentCredentials::default()));
            let Ok(kept) = evidence else { return };
            if kept.values.contains(value) {
                return;
            }
            kept.bytes += value.len();
            if kept.bytes > MAX_FRAGMENT_BYTES {
                *evidence = Err(());
            } else {
                kept.values.insert(value.to_owned());
            }
        });
    }

    pub(crate) fn browser_ended(&mut self) {
        self.dropped += self.tabs.len() as u64;
        self.tabs.clear();
        self.scopes.clear();
        self.workflows.clear();
        self.fragments.clear();
        self.missed_events = false;
        self.unconfirmed.clear();
        self.scope_changed += 1;
    }

    pub(crate) fn closed(&mut self, client: &str) {
        self.workflows.retain(|(tab, _), _| tab != client);
        self.fragments.remove(client);
        self.unconfirmed.remove(client);
        if self.scopes.remove(client).is_some() {
            self.scope_changed += 1;
        }
        if let Some(at) = self.tabs.iter().position(|tab| tab.client == client) {
            self.tabs.remove(at);
            self.dropped += 1;
        }
    }

    /// The tabs something is kept of. Each of `tabs` has a scope.
    pub(crate) fn kept(&self) -> HashSet<String> {
        let workflows = self.workflows.keys().map(|(tab, _)| tab);
        let kept = workflows.chain(self.scopes.keys());
        let kept = kept.chain(self.fragments.keys()).chain(&self.unconfirmed);
        kept.cloned().collect()
    }

    /// Kept like the tab's own redactor in [`crate::secrets::Tabs`]: one per
    /// open tab and caller. It never keeps a workflow from running.
    pub(super) fn secret_workflow(&mut self, access: &Access, client: &str, redactor: &Redactor) {
        let Some(actor) = brief_actor(access) else {
            return;
        };
        let evidence = self
            .workflows
            .entry((client.into(), actor.map(str::to_owned)))
            .or_insert(Ok(None));
        if let Ok(known) = evidence {
            *evidence = Redactor::for_brief(
                known.iter().map(Arc::as_ref).chain([redactor]),
                std::iter::empty(),
            );
        }
    }

    fn own_fragments(&self, access: &Access) -> Vec<Result<FragmentCredentials, ()>> {
        self.scopes
            .iter()
            .filter(|(_, scope)| scope.belongs_to(access))
            .filter_map(|(client, _)| self.fragments.get(client).cloned())
            .collect()
    }

    fn redact_workflows(&self, access: &Access, read: &mut Read<'_>) {
        let actor = brief_actor(access);
        for ((_, caller), evidence) in &self.workflows {
            if actor == Some(caller.as_deref()) {
                read.redact_with(evidence);
            }
        }
    }

    pub(crate) fn workflow(&mut self, client: &str, selectors: Vec<crate::workflow::SelectorUse>) {
        let Some(tab) = self.unmixed_tab(client) else {
            return;
        };
        for used in selectors {
            if let Some(url) = used.url.as_deref().and_then(parse_url) {
                tab.selector(&url.origin().ascii_serialization(), &used.css);
            } else {
                tab.selectors_omitted += 1;
            }
        }
    }

    pub(crate) fn inspected(&mut self, access: &Access, client: &str, found: &Inspected) {
        if !self
            .scopes
            .get(client)
            .is_some_and(|scope| scope.belongs_to(access))
        {
            return;
        }
        let Some(tab) = self.unmixed_tab(client) else {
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

pub(super) async fn before_action(
    ws: &impl Context,
    events: &crate::Stream,
    access: &Access,
    client: &str,
    tab: &TabId,
) {
    {
        let mut observed = lock(&events.brief);
        if !observed.handover(access, client) {
            observed.changed(access, client, Err(()));
            return;
        }
    }
    // Both the snapshot and the scope change precede the first foreign
    // action. Another foreign action must wait until the snapshot is done.
    let _transition = events.brief_transition.lock().await;
    if !lock(&events.brief).handover(access, client) {
        return;
    }
    let known = tokio::time::timeout(SHORT_READ, ws.typed_passwords(tab))
        .await
        .ok()
        .and_then(Result::ok)
        .ok_or(())
        .map(|passwords| Redactor::passwords(&passwords));
    lock(&events.brief).changed(access, client, known);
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

impl Service {
    pub(super) async fn site_brief(
        &self,
        entry: &Arc<WorkspaceEntry<Ctx<DynContext>>>,
        access: &Access,
        client: &str,
        caps: &[Capability],
    ) -> Result<Reply, ErrorBody> {
        let _active = crate::Active::enter(&self.activity);
        let _call = crate::Counted::enter(&entry.calls);
        let client = canonical_tab(client);
        let open = lock(&entry.tabs).open().to_vec();
        let (tabs, password_tabs, scope, omitted) = {
            let observed = lock(&entry.events.brief);
            let mut tabs = Vec::new();
            let mut omitted = observed.dropped;
            let own_scope = |tab: &str| {
                observed
                    .scopes
                    .get(tab)
                    .filter(|scope| scope.belongs_to(access))
            };
            for tab in observed.tabs.iter().rev() {
                let Some(scope) = own_scope(&tab.client) else {
                    continue;
                };
                if scope.before_mix.is_some() {
                    if tab.client == client {
                        return Err(forbidden(
                            "the selected tab has activity from another caller",
                        ));
                    }
                    omitted += 1;
                } else if tab.client == client {
                    tabs.insert(0, tab.clone());
                } else {
                    tabs.push(tab.clone());
                }
            }
            if tabs.first().is_none_or(|t| t.client != client) {
                return Err(forbidden("choose a tab opened by this session"));
            }
            omitted += tabs.len().saturating_sub(MAX_TABS) as u64;
            let password_tabs = open
                .iter()
                .filter_map(|tab| Some((tab.clone(), own_scope(tab)?.before_mix.clone())))
                .collect::<Vec<_>>();
            (tabs, password_tabs, observed.scope_changed, omitted)
        };
        let scope_changed = || lock(&entry.events.brief).scope_changed != scope;
        let retry = || {
            err(
                ErrorCode::Busy,
                "tab ownership changed during the brief; retry",
            )
        };
        let mut read = Read::new(caps);
        read.gap(Gap::TabsOmitted, omitted);
        let Some((ws, anchor)) = crate::live_tab(entry, &client).await else {
            if scope_changed() {
                return Err(retry());
            }
            read.gap(Gap::TabUnavailable, 1);
            return Ok(Reply::SiteBrief(Box::new(read.finish(self.nonce.clone()))));
        };
        // The brief needs this URL, so it may use the whole read budget; a
        // just-opened tab on a busy host can take longer than a short read.
        let anchor_info = read.get(ws.tab_info(&anchor), READ_TIME).await;
        if scope_changed() {
            return Err(retry());
        }
        let anchor_info = anchor_info.ok_or_else(|| {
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
        read.values.url_credentials(&anchor_url);
        read.site = Some(anchor_url.clone());
        let site = parse_url(&origin.ascii_serialization());
        let site = site.into_iter().collect();
        read.site_withheld = read.without_held(&*ws, &anchor, site).await.is_empty();
        let epoch = entry.binding.lock().await.epoch;
        for (client, before_mix) in &password_tabs {
            if let Some(known) = before_mix {
                read.redact_with(known);
                continue;
            }
            let Some(id) = engine_tab(client, epoch) else {
                continue;
            };
            if let Some(passwords) = read.get(ws.typed_passwords(&TabId(id)), SHORT_READ).await {
                read.known.extend(Redactor::passwords(&passwords));
            } else if lock(&entry.tabs).is_open(client) {
                read.redaction_unavailable();
            }
            if read.values.redaction_incomplete && Instant::now() >= read.until - FINISH_TIME {
                break;
            }
        }
        let mut candidates = Vec::new();
        let mut live_tabs = Vec::new();
        for (index, observed) in tabs.into_iter().enumerate() {
            let Some(id) = engine_tab(&observed.client, epoch) else {
                if index < MAX_TABS {
                    read.gap(Gap::TabUnavailable, 1);
                }
                continue;
            };
            let tab = TabId(id);
            let Some(mut traffic) = read
                .get(ws.brief_traffic(&tab, crate::redact::is_secret), SHORT_READ)
                .await
            else {
                if index < MAX_TABS {
                    read.gap(Gap::TabUnavailable, 1);
                }
                if lock(&entry.tabs).is_open(&observed.client) {
                    read.redaction_unavailable();
                }
                continue;
            };
            read.traffic_credentials(&mut traffic).await;
            if index >= MAX_TABS {
                continue;
            }
            let current = if tab == anchor {
                Some(anchor_url.clone())
            } else {
                read.get(ws.tab_info(&tab), SHORT_READ)
                    .await
                    .and_then(|info| parse_url(&info.url))
            };
            let current_here = current.as_ref().is_some_and(|url| url.origin() == origin);
            read.gap(Gap::PagesOmitted, observed.pages_omitted);
            let pages = observed.pages.iter().cloned().chain(current);
            let pages = pages.filter(|url| url.origin() == origin).collect();
            for url in read.without_held(&*ws, &tab, pages).await {
                read.page(url);
            }
            read.candidates(
                traffic,
                &observed,
                live_tabs.len(),
                &anchor_url,
                &mut candidates,
            );
            candidates.sort_by_key(|r| (r.priority, r.tab, Reverse(r.number)));
            read.gap(
                Gap::RequestsOmitted,
                candidates.len().saturating_sub(MAX_REQUESTS) as u64,
            );
            candidates.truncate(MAX_REQUESTS);
            live_tabs.push((tab, observed, current_here));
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
            let (tab, _, _) = &live_tabs[candidate.tab];
            read.exchange(&*ws, tab, candidate).await;
        }
        for (tab, observed, current_here) in live_tabs {
            if current_here {
                read.current(&*ws, &tab, &observed, &origin).await;
            }
        }
        // After the last read: a page can commit while the brief reads.
        let (fragments, missed_events) = {
            let observed = lock(&entry.events.brief);
            observed.redact_workflows(access, &mut read);
            (observed.own_fragments(access), observed.missed_events)
        };
        read.gap(Gap::TrafficMissed, u64::from(missed_events));
        for fragments in fragments {
            read.fragment_credentials(fragments);
        }
        if scope_changed() {
            return Err(retry());
        }
        let brief = read.finish(self.nonce.clone());
        if scope_changed() {
            return Err(retry());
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
    body_bytes: usize,
    gaps: BTreeMap<Gap, u64>,
    pages: Vec<Url>,
    exchanges: Vec<Exchange>,
    script_paths: Vec<Url>,
    actions: Vec<ActionPoint>,
    elements: Vec<BriefElement>,
    values: Values,
    known: Vec<Arc<Redactor>>,
    site: Option<Url>,
    /// Its host is not to be shown.
    site_withheld: bool,
}

impl<'a> Read<'a> {
    fn new(caps: &'a [Capability]) -> Self {
        let mut read = Self {
            caps,
            until: Instant::now() + READ_TIME,
            body_bytes: MAX_BODY_BYTES,
            gaps: BTreeMap::new(),
            pages: Vec::new(),
            exchanges: Vec::new(),
            script_paths: Vec::new(),
            actions: Vec::new(),
            elements: Vec::new(),
            values: Values::default(),
            known: Vec::new(),
            site: None,
            site_withheld: false,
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
        let read_until = self.until - FINISH_TIME;
        if now >= read_until {
            return None;
        }
        let deadline = read_until.min(now + take);
        tokio::time::timeout_at(deadline.into(), future)
            .await
            .ok()?
            .ok()
    }

    /// The addresses of `urls` with a path in which the tab's app hides nothing,
    /// all that the brief shows of them. The app does not tell what its password
    /// fields held, so the others are left out.
    async fn without_held<C: Context>(&mut self, ws: &C, tab: &TabId, urls: Vec<Url>) -> Vec<Url> {
        let path = |url: &Url| {
            let mut url = url.clone();
            url.set_query(None);
            url.set_fragment(None);
            ShownText::Address(url.into())
        };
        let texts: Vec<_> = urls.iter().map(path).collect();
        let hidden = match self.get(ws.hidden_by_app(tab, &texts), SHORT_READ).await {
            Some(None) => return urls,
            Some(Some(hidden)) => hidden,
            None => Vec::new(),
        };
        let all = urls.len();
        let same = texts
            .iter()
            .zip(hidden)
            .map(|(text, hidden)| text.text() == hidden);
        let kept = urls.into_iter().zip(same).filter(|(_, same)| *same);
        let kept: Vec<_> = kept.map(|(url, _)| url).collect();
        self.gap(Gap::PagesOmitted, (all - kept.len()) as u64);
        kept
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

    fn redact_with(&mut self, evidence: &RedactionEvidence) {
        match evidence {
            Ok(known) => self.known.extend(known.iter().cloned()),
            Err(()) => self.redaction_unavailable(),
        }
    }

    fn redaction_unavailable(&mut self) {
        self.values.redaction_incomplete = true;
        self.gap(Gap::RedactionEvidenceUnavailable, 1);
    }

    fn fragment_credentials(&mut self, fragments: Result<FragmentCredentials, ()>) {
        let Ok(fragments) = fragments else {
            self.redaction_unavailable();
            return;
        };
        for value in fragments.values {
            if Instant::now() >= self.until {
                self.redaction_unavailable();
                return;
            }
            self.values.learn(&value, true);
        }
    }

    async fn traffic_credentials(&mut self, traffic: &mut clast_browser_engine::BriefTraffic) {
        let deadline = self.until - FINISH_TIME;
        for (_, headers) in traffic.credential_headers.drain() {
            if Instant::now() >= deadline {
                self.redaction_unavailable();
                return;
            }
            for (name, value) in headers {
                self.values.header(&name, &value);
            }
            tokio::task::consume_budget().await;
        }
        for entry in &traffic.entries {
            if Instant::now() >= deadline {
                self.redaction_unavailable();
                return;
            }
            for raw in
                std::iter::once(entry.request.url.as_str()).chain(entry.document_url.as_deref())
            {
                if raw.contains(['@', '?', '#'])
                    && let Some(url) = parse_endpoint_url(raw)
                {
                    self.values.url_credentials(&url);
                }
            }
            tokio::task::consume_budget().await;
        }
    }

    fn candidates(
        &mut self,
        traffic: clast_browser_engine::BriefTraffic,
        observed: &ObservedTab,
        tab: usize,
        anchor: &Url,
        out: &mut Vec<Candidate>,
    ) {
        self.gap(Gap::RequestsDropped, traffic.dropped);
        self.gap(Gap::TrafficMissed, u64::from(traffic.missed_events));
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

    async fn exchange<C: Context>(&mut self, ws: &C, tab: &TabId, candidate: Candidate) {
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
                        match body.bytes.as_ref().filter(|_| !body.truncated) {
                            Some(bytes) if self.allow_body(bytes.len()) => {
                                exchange.request = Payload::sent(
                                    crate::traffic::body(body, &step.request_headers),
                                    &mut self.values,
                                );
                                self.gap(
                                    Gap::RequestBodyUnavailable,
                                    u64::from(exchange.request.is_none()),
                                );
                            }
                            None => self.gap(Gap::RequestBodyUnavailable, 1),
                            Some(_) => {}
                        }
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
        if json_response && self.caps.contains(&Capability::Network) {
            exchange.response = self.response(ws, tab, &r).await;
        } else if json_response || matches!(r.resource_type.as_str(), "XHR" | "Fetch") {
            self.gap(Gap::ResponseBodyUnavailable, 1);
        }
        self.exchanges.push(exchange);
    }

    fn allow_body(&mut self, bytes: usize) -> bool {
        if take_bytes(&mut self.body_bytes, bytes) {
            return true;
        }
        self.gap(Gap::BodyBudgetExceeded, 1);
        false
    }

    async fn response<C: Context>(
        &mut self,
        ws: &C,
        tab: &TabId,
        request: &NetworkRequest,
    ) -> Option<Payload> {
        if self.body_bytes == 0 {
            self.gap(Gap::BodyBudgetExceeded, 1);
            return None;
        }
        let max = MAX_BODY.min(self.body_bytes);
        let guard = self.get(ws.hold_live_tab(tab), SHORT_READ).await.flatten();
        let body = if guard.is_some() {
            self.get(ws.response_body(tab, &request.id, max), SHORT_READ)
                .await
        } else {
            None
        };
        drop(guard);
        if let Some(body) = body.filter(|b| b.url == request.url) {
            if body.truncated && max < MAX_BODY {
                self.gap(Gap::BodyBudgetExceeded, 1);
                return None;
            }
            if !body.truncated {
                let bytes = match &body.content {
                    BodyContent::Text(text) => text.as_bytes(),
                    BodyContent::Binary(bytes) => bytes,
                };
                if !self.allow_body(bytes.len()) {
                    return None;
                }
                if let Some(payload) = Payload::json(bytes, &mut self.values, true) {
                    return Some(payload);
                }
            }
        }
        self.gap(Gap::ResponseBodyUnavailable, 1);
        None
    }

    async fn current<C: Context>(
        &mut self,
        ws: &C,
        tab: &TabId,
        observed: &ObservedTab,
        origin: &Origin,
    ) {
        let guard = self.get(ws.hold_live_tab(tab), SHORT_READ).await.flatten();
        if self.caps.contains(&Capability::Inspect) {
            self.gap(Gap::SelectorsOmitted, observed.selectors_omitted);
            for (_, selector) in observed
                .selectors
                .iter()
                .filter(|(site, _)| site == &origin.ascii_serialization())
            {
                if guard.is_none() {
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
        if guard.is_none() {
            self.gap(Gap::ScriptSourcesOmitted, 1);
            return;
        }
        let query = ScriptQuery {
            contains: Some("fetch".into()),
            ..Default::default()
        };
        let time = Duration::from_secs(2);
        let until = self.until.min(Instant::now() + time);
        let found = self.get(ws.scripts(tab, &query, until), time).await;
        drop(guard);
        let Some(found) = found else {
            self.gap(Gap::ScriptSourcesOmitted, 1);
            return;
        };
        if parse_url(&found.url).is_none_or(|url| url.origin() != *origin) {
            self.gap(Gap::ScriptSourcesOmitted, 1);
            return;
        }
        self.gap(Gap::ScriptSourcesOmitted, found.unread as u64);
        let mut bytes = 0;
        for script in found.scripts {
            let Some(source) = script.source else {
                continue;
            };
            // Another site's frame runs its scripts on its own origin.
            let base = parse_url(&script.document).filter(|url| url.origin() == *origin);
            let Some(base) = base else { continue };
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
        let known = match Redactor::for_brief(
            self.known.iter().map(Arc::as_ref),
            self.values.take_credentials(),
        ) {
            Ok(known) => known,
            Err(()) => {
                self.values.credentials_overflow = true;
                None
            }
        };
        let host_known = known.as_ref().and_then(|known| known.for_host());
        self.gap(
            Gap::TimeLimitReached,
            u64::from(Instant::now() >= self.until - FINISH_TIME),
        );
        let names = Names {
            values: &self.values,
            known: known.as_deref(),
        };
        let mut withheld = 0;
        let site = self.site.as_ref().map(Url::origin);
        let mut out = SiteBrief {
            untrusted: true,
            nonce,
            origin: self.site.as_ref().map(|url| match self.site_withheld {
                true => "[redacted]".to_owned(),
                false => brief_origin(url, &names, host_known.as_deref(), &mut withheld),
            }),
            pages: Vec::new(),
            endpoints: Vec::new(),
            actions: Vec::new(),
            elements: Vec::new(),
            gaps: self.gaps,
        };
        let paths: BTreeSet<_> = self.pages.iter().map(|url| names.path(url, 0)).collect();
        out.pages.extend(paths);
        let inferred = inferred_segments(&self.exchanges, &names, self.until);
        let mut grouped = Vec::<Endpoint>::new();
        let mut indexes = HashMap::new();
        let mut action_requests = vec![Vec::new(); self.actions.len()];
        let mut fields_omitted = 0;
        let mut endpoints_omitted = 0;
        let mut unattributed = 0;
        let mut operation_count = 0;
        let exchanges = self.exchanges.len();
        for (index, (exchange, inferred)) in self.exchanges.into_iter().zip(inferred).enumerate() {
            if Instant::now() >= self.until {
                *out.gaps.entry(Gap::RequestsOmitted).or_default() += (exchanges - index) as u64;
                break;
            }
            withheld += u64::from(exchange.method.is_none());
            let path = names.path(&exchange.url, inferred);
            let origin = exchange.url.origin();
            let body_operation = exchange.request.as_ref().and_then(Payload::operation);
            let query_operation = body_operation
                .is_none()
                .then(|| graphql::from_url(&exchange.url))
                .flatten();
            let operation = body_operation.or(query_operation.as_ref());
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
                    if site.as_ref().is_some_and(|site| site != &key.0) {
                        endpoint.origin = Some(brief_origin(
                            &exchange.url,
                            &names,
                            host_known.as_deref(),
                            &mut withheld,
                        ));
                    }
                    if let Some(operation) = operation {
                        operation_count += 1;
                        endpoint.operation = Some(operation_count);
                        endpoint.operation_name = operation
                            .name
                            .as_ref()
                            .filter(|name| {
                                let keep = names.safe(name);
                                withheld += u64::from(!keep);
                                keep
                            })
                            .cloned();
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
                endpoint
                    .request
                    .add_before(&request, &names, &mut withheld, self.until);
            }
            if let Some(response) = exchange.response {
                endpoint
                    .response
                    .add_before(&response, &names, &mut withheld, self.until);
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
            if requests.is_empty() && action.origin != site {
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
        if Instant::now() >= self.until {
            out.gaps.insert(Gap::TimeLimitReached, 1);
        }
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

fn brief_origin(
    url: &Url,
    names: &Names<'_>,
    host_known: Option<&Redactor>,
    withheld: &mut u64,
) -> String {
    let show = url
        .host_str()
        .is_some_and(|host| host.len() <= MAX_CREDENTIAL_TEXT && names.safe_with(host, host_known))
        && url.port().is_none_or(|port| names.safe(&port.to_string()));
    if show {
        url.origin().ascii_serialization()
    } else {
        *withheld += 1;
        "[redacted]".into()
    }
}

fn inferred_segments(exchanges: &[Exchange], names: &Names, until: Instant) -> Vec<u8> {
    let mut groups = HashMap::<_, Vec<(usize, &str)>>::new();
    for (index, exchange) in exchanges.iter().enumerate() {
        if Instant::now() >= until {
            break;
        }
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

fn parse_url(raw: &str) -> Option<Url> {
    let url = parse_endpoint_url(raw)?;
    matches!(url.scheme(), "http" | "https").then_some(url)
}

pub(super) async fn committed_origin(ws: &impl Context, tab: &TabId) -> Option<Origin> {
    let info = tokio::time::timeout(SHORT_READ, ws.tab_info(tab))
        .await
        .ok()?
        .ok()?;
    parse_url(&info.url).map(|url| url.origin())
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
    use clast_browser_engine::CloseReason::{Client, Person};
    use clast_browser_protocol::{ConsoleLog, ConsoleMessage, Level, Untrusted};
    use clast_browser_sdk::describe_site_brief;
    use serde_json::{Value, json};

    fn push(
        read: &mut Read,
        method: &str,
        url: &str,
        request: Option<Value>,
        response: Option<Value>,
    ) {
        let url = Url::parse(url).unwrap();
        read.values.url(&url);
        let request =
            request.and_then(|v| Payload::json(v.to_string().as_bytes(), &mut read.values, false));
        let response =
            response.and_then(|v| Payload::json(v.to_string().as_bytes(), &mut read.values, true));
        read.exchanges.push(Exchange {
            url,
            method: Some(method.into()),
            status: Some(200),
            action: None,
            request,
            response,
        });
    }

    #[test]
    fn site_brief_review_preserves_a_record_with_one_matching_key() {
        let mut read = Read::new(&[]);
        push(
            &mut read,
            "GET",
            "https://shop.test/api/account",
            None,
            Some(json!({"user": {"role": "user"}, "account": {}})),
        );
        let brief = read.finish("fixture".into());
        let fields = &brief.endpoints[0].response;
        assert!(fields.iter().any(|field| field.field == "user.role"));
        assert!(fields.iter().any(|field| field.field == "account"));
    }

    #[test]
    fn site_brief_review_masks_a_map_with_two_matching_keys_after_repeated_fetches() {
        let mut read = Read::new(&[]);
        for _ in 0..2 {
            push(
                &mut read,
                "GET",
                "https://shop.test/api/balances",
                None,
                Some(json!({
                    "members": ["blueboat", "redkite"],
                    "balances": {"blueboat": 5, "redkite": 7, "greenleaf": 9},
                })),
            );
        }
        let brief = read.finish("fixture".into());
        let fields = &brief.endpoints[0].response;
        assert!(fields.iter().any(|field| field.field == "balances.{key}"));
        assert!(
            !fields.iter().any(
                |field| field.field.starts_with("balances.") && field.field != "balances.{key}"
            )
        );
    }

    #[test]
    fn site_brief_review_separates_unnamed_persisted_document_ids() {
        for field in ["documentId", "doc_id", "id"] {
            for in_url in [false, true] {
                for companion in ["variables", "extensions"] {
                    let mut read = Read::new(&[]);
                    let hashes = ["a".repeat(32), "b".repeat(32)];
                    for hash in &hashes {
                        let mut url = Url::parse("https://shop.test/graphql").unwrap();
                        let body = if in_url {
                            url.query_pairs_mut()
                                .append_pair(field, hash)
                                .append_pair(companion, "{}");
                            None
                        } else {
                            Some(json!({field: hash, companion: {}}))
                        };
                        push(
                            &mut read,
                            if in_url { "GET" } else { "POST" },
                            url.as_str(),
                            body,
                            None,
                        );
                        push(
                            &mut read,
                            "POST",
                            "https://shop.test/api/echo",
                            None,
                            Some(json!({format!("key{hash}"): 1})),
                        );
                    }
                    let brief = read.finish("fixture".into());
                    let operations: Vec<_> = brief
                        .endpoints
                        .iter()
                        .filter(|e| e.path == "/graphql")
                        .collect();
                    assert_eq!(
                        operations.iter().map(|e| e.operation).collect::<Vec<_>>(),
                        [Some(1), Some(2)],
                        "{field} with {companion}, in query string: {in_url}"
                    );
                    assert!(operations.iter().all(|e| e.operation_name.is_none()));
                    let json = serde_json::to_string(&brief).unwrap();
                    let text = describe_site_brief(&brief);
                    for hash in &hashes {
                        assert!(!json.contains(hash) && !text.contains(hash));
                    }
                }
            }
        }
    }

    #[test]
    fn site_brief_review_learns_a_basic_key_with_an_empty_password() {
        let mut read = Read::new(&[]);
        // Base64 of "quietapikeyvalue:".
        read.values
            .header("Authorization", "Basic cXVpZXRhcGlrZXl2YWx1ZTo=");
        push(
            &mut read,
            "GET",
            "https://shop.test/api/keys/quietapikeyvalue",
            None,
            Some(json!({"quietapikeyvalue": 1})),
        );
        let brief = read.finish("fixture".into());
        assert_eq!(brief.endpoints[0].path, "/api/keys/{id}");
        assert!(
            !serde_json::to_string(&brief)
                .unwrap()
                .contains("quietapikeyvalue")
        );
        assert!(!describe_site_brief(&brief).contains("quietapikeyvalue"));
    }

    #[test]
    fn site_brief_keeps_preference_words_and_never_uses_credential_prefixes() {
        let mut read = Read::new(&[]);
        read.values
            .header("Cookie", "lang=en; seen=1; mode=dark; uid=user_8f3a");
        read.values
            .header("Access-Control-Allow-Credentials", "true");
        let body = json!({"content": "x", "open": true, "address1": "y", "user": {}, "dark": true, "true": 1});
        for path in [
            "/api/events",
            "/api/agents",
            "/api/v1/user",
            "/en/dark/true",
            "/api/pre-user_8f3a-end",
        ] {
            push(
                &mut read,
                "GET",
                &format!("https://shop.test{path}?currency=USD"),
                None,
                Some(body.clone()),
            );
        }
        let brief = read.finish("fixture".into());
        let paths: Vec<_> = brief.endpoints.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(
            paths,
            [
                "/api/events",
                "/api/agents",
                "/api/v1/user",
                "/en/dark/true",
                "/api/{id}"
            ]
        );
        let endpoint = &brief.endpoints[0];
        assert_eq!(endpoint.parameters, ["currency"]);
        assert_eq!(
            endpoint
                .response
                .iter()
                .map(|f| f.field.as_str())
                .collect::<Vec<_>>(),
            ["address1", "content", "dark", "open", "true", "user"]
        );
    }

    #[test]
    fn site_brief_learns_authorization_schemes_and_decoded_basic() {
        for (header, expected) in [
            ("Bearer quietcanary", vec!["quietcanary"]),
            ("Token quietcanary", vec!["quietcanary"]),
            ("ApiKey quietcanary", vec!["quietcanary"]),
            ("DPoP quietcanary", vec!["quietcanary"]),
            ("Basic YWRhOnF1aWV0Y2FuYXJ5", vec!["quietcanary"]),
            (
                r#"Digest username="quietuser", realm="shop, inc", response="quietcanary""#,
                vec!["quietcanary"],
            ),
        ] {
            let mut read = Read::new(&[]);
            read.values.header("authorization", header);
            for &value in &expected {
                push(
                    &mut read,
                    "GET",
                    &format!("https://shop.test/feed/{value}?{value}=1"),
                    None,
                    Some(json!({value: 1})),
                );
            }
            let brief = read.finish("fixture".into());
            let json = serde_json::to_string(&brief).unwrap();
            let text = describe_site_brief(&brief);
            for value in expected {
                assert!(
                    !json.contains(value) && !text.contains(value),
                    "{header}: {text}"
                );
            }
        }
    }

    #[test]
    fn site_brief_digest_preserves_routes_and_hides_secrets() {
        let mut read = Read::new(&[]);
        for path in ["/api/users", "/api/streams"] {
            read.values.header(
                "authorization",
                &format!(r#"Digest username="displayname", realm="test, shop", uri="{path}", response="digestcanary", nonce="noncecanary", cnonce="clientcanary", opaque="opaquecanary", qop=auth, nc=00000001, algorithm=SHA-256"#),
            );
            push(
                &mut read,
                "GET",
                &format!("https://shop.test{path}"),
                None,
                Some(json!({
                    "displayname": 1, "digestcanary": 2, "noncecanary": 3,
                    "clientcanary": 4, "opaquecanary": 5,
                })),
            );
        }
        let brief = read.finish("fixture".into());
        assert_eq!(
            brief
                .endpoints
                .iter()
                .map(|e| e.path.as_str())
                .collect::<Vec<_>>(),
            ["/api/users", "/api/streams"]
        );
        let json = serde_json::to_string(&brief).unwrap();
        let text = describe_site_brief(&brief);
        assert!(json.contains("displayname") && text.contains("displayname"));
        for secret in [
            "digestcanary",
            "noncecanary",
            "clientcanary",
            "opaquecanary",
        ] {
            assert!(!json.contains(secret) && !text.contains(secret));
        }
    }

    #[test]
    fn site_brief_keeps_ordinary_credential_named_values() {
        let mut read = Read::new(&[]);
        read.values.header(
            "Cookie",
            "last_section=products; returnTo=/api/items; session=quietcanary; pref=AbX9_y7m",
        );
        read.values
            .header("Authorization", "Basic YWRtaW46cXVpZXRwYXNzd29yZA==");
        push(
            &mut read,
            "POST",
            "https://shop.test/api/items?key=name",
            Some(
                json!({"authMethod": "email", "sessionStatus": "active", "sessionToken": "https://shop.test/api/items"}),
            ),
            Some(json!({
                "email": 1, "name": 2, "active": 3, "products": 4, "admin": 5,
                "quietcanary": 6, "quietpassword": 7, "AbX9_y7m": 8,
            })),
        );
        let brief = read.finish("fixture".into());
        assert_eq!(brief.endpoints[0].path, "/api/items");
        let json = serde_json::to_string(&brief).unwrap();
        let text = describe_site_brief(&brief);
        for word in ["email", "name", "active", "products", "admin"] {
            assert!(
                json.contains(&format!(r#""field":"{word}""#)) && text.contains(word),
                "{word}: {text}"
            );
        }
        for secret in ["quietcanary", "quietpassword", "AbX9_y7m"] {
            assert!(
                !json.contains(secret) && !text.contains(secret),
                "{secret}: {text}"
            );
        }
    }

    #[test]
    fn site_brief_rotating_long_cookies_keep_the_credential_budget() {
        let mut read = Read::new(&[]);
        for i in 0..400 {
            let value = format!("fixture-{i}-{}", "x".repeat(1500));
            read.values
                .header("Set-Cookie", &format!("session={value}; HttpOnly"));
        }
        read.values.header("Cookie", "session=quietcanary");
        push(
            &mut read,
            "GET",
            "https://shop.test/api/items/quietcanary",
            None,
            None,
        );
        let brief = read.finish("fixture".into());
        assert_eq!(brief.endpoints[0].path, "/api/items/{id}");
        assert!(!brief.gaps.contains_key(&Gap::CredentialLimitReached));
    }

    #[test]
    fn site_brief_rotating_short_cookies_preserve_names() {
        let mut read = Read::new(&[]);
        for response in 0..1_000 {
            for cookie in 0..5 {
                read.values.header(
                    "Set-Cookie",
                    &format!("session{cookie}=roll{cookie}-{response:04}; HttpOnly"),
                );
            }
        }
        push(
            &mut read,
            "GET",
            "https://shop.test/api/catalog",
            None,
            None,
        );
        let brief = read.finish("fixture".into());
        assert_eq!(brief.endpoints[0].path, "/api/catalog");
        assert!(!brief.gaps.contains_key(&Gap::CredentialLimitReached));
    }

    #[tokio::test]
    async fn site_brief_credential_scan_stops_at_deadline() {
        let mut read = Read::new(&[]);
        read.until = Instant::now();
        let mut traffic = clast_browser_engine::BriefTraffic {
            entries: Vec::new(),
            credential_headers: HashMap::from([(
                "one".into(),
                vec![("Cookie".into(), "session=quietcanary".into())],
            )]),
            now: TrafficPoint {
                log: 0,
                requests: 0,
                messages: 0,
                documents: 0,
            },
            dropped: 0,
            missed_events: false,
        };
        read.traffic_credentials(&mut traffic).await;
        let brief = read.finish("fixture".into());
        assert_eq!(brief.gaps.get(&Gap::RedactionEvidenceUnavailable), Some(&1));
        assert_eq!(brief.gaps.get(&Gap::TimeLimitReached), Some(&1));
    }

    #[test]
    fn site_brief_learns_credentials_from_fragment_parameters() {
        for fragment in [
            "access_token=quietcredential&mode=test",
            "/callback?access_token=quietcredential",
            "/access_token=quietcredential",
            "/item;id=3?access_token=quietcredential",
            "!/callback!access_token=quietcredential",
            "/callback?state=active&code=quietcredential",
            "access_token=%71uietcredential",
        ] {
            let mut read = Read::new(&[]);
            let callback = Url::parse(&format!("https://shop.test/#{fragment}")).unwrap();
            read.values.url_credentials(&callback);
            push(
                &mut read,
                "GET",
                "https://shop.test/api/vquietcredential",
                None,
                None,
            );
            let brief = read.finish("fixture".into());
            assert_eq!(brief.endpoints[0].path, "/api/{id}", "{fragment}");
        }
    }

    #[test]
    fn site_brief_keeps_graphql_document_ids_private_with_a_fragment_query() {
        let mut read = Read::new(&[]);
        let id = "a".repeat(32);
        let graphql = format!("https://shop.test/graphql?id={id}&variables=%7B%7D#query=local");
        push(&mut read, "GET", &graphql, None, None);
        push(
            &mut read,
            "GET",
            &format!("https://shop.test/api/v{id}"),
            None,
            None,
        );
        let brief = read.finish("fixture".into());
        assert_eq!(brief.endpoints[0].operation, Some(1));
        assert_eq!(brief.endpoints[1].path, "/api/{id}");
    }

    #[test]
    fn site_brief_distinguishes_search_text_from_graphql() {
        let mut read = Read::new(&[]);
        push(
            &mut read,
            "POST",
            "https://shop.test/find",
            Some(json!({"query": "subscription cancellation"})),
            None,
        );
        push(
            &mut read,
            "GET",
            "https://shop.test/search?query=query+smith",
            None,
            None,
        );
        for invalid in [
            r#"query Smith($term: String = "{ a }")"#,
            "query 9Smith { name }",
            "fragment Details on Item { name }",
        ] {
            assert!(
                graphql::operation(invalid, Some("Details")).is_none(),
                "{invalid}"
            );
        }
        let brief = read.finish("fixture".into());
        assert!(
            brief.endpoints.iter().all(|e| e.operation.is_none()),
            "{brief:?}"
        );
    }

    #[test]
    fn site_brief_distinguishes_persisted_and_batched_graphql_operations() {
        for kind in ["GET", "batch", "hash"] {
            let mut read = Read::new(&[]);
            for (name, hash) in [("Prices", "first-test-hash"), ("Stock", "second-test-hash")] {
                let mut url = Url::parse("https://shop.test/graphql").unwrap();
                let extensions = json!({"persistedQuery": {"version": 1, "sha256Hash": hash}});
                let request = match kind {
                    "GET" => {
                        url.query_pairs_mut()
                            .append_pair("operationName", name)
                            .append_pair("extensions", &extensions.to_string());
                        None
                    }
                    "batch" => Some(
                        json!([{"query": "{ common }"}, {"operationName": name, "query": format!("query {name} {{ result }}")} ]),
                    ),
                    _ => Some(json!({"extensions": extensions})),
                };
                push(
                    &mut read,
                    if kind == "GET" { "GET" } else { "POST" },
                    url.as_str(),
                    request,
                    None,
                );
            }
            if kind != "batch" {
                push(
                    &mut read,
                    "GET",
                    "https://shop.test/echo/first-test-hash",
                    None,
                    None,
                );
            }
            let brief = read.finish("fixture".into());
            let operations: Vec<_> = brief
                .endpoints
                .iter()
                .filter(|e| e.path == "/graphql")
                .collect();
            assert_eq!(
                operations.iter().map(|e| e.operation).collect::<Vec<_>>(),
                [Some(1), Some(2)],
                "{kind}"
            );
            if kind == "GET" {
                assert_eq!(
                    operations
                        .iter()
                        .map(|e| e.operation_name.as_deref())
                        .collect::<Vec<_>>(),
                    [Some("Prices"), Some("Stock")]
                );
            }
            let json = serde_json::to_string(&brief).unwrap();
            assert!(
                !json.contains("test-hash") && !describe_site_brief(&brief).contains("test-hash")
            );
        }
    }

    #[test]
    fn site_brief_masks_value_keyed_objects_but_keeps_projected_record_fields() {
        let mut read = Read::new(&[]);
        push(
            &mut read,
            "POST",
            "https://shop.test/team/blueboat?sort=price&fields=name,price&one=name&two=price",
            Some(json!({"fields": ["name", "price"]})),
            Some(json!({
                "members": ["blueboat", "redkite"],
                "balances": {"blueboat": 5, "redkite": 7},
                "roles": {"blueboat": {"admin": true}},
                "item": {"name": "Desk lamp", "price": 32},
            })),
        );
        let brief = read.finish("fixture".into());
        let json = serde_json::to_string(&brief).unwrap();
        assert!(
            !json.contains("blueboat") && !json.contains("redkite"),
            "{json}"
        );
        for field in [
            "balances.{key}",
            "roles.{key}.admin",
            "item.name",
            "item.price",
        ] {
            assert!(json.contains(field), "{field}: {json}");
        }
    }

    #[test]
    fn site_brief_masks_maps_past_projection_limit_and_sparse_matches() {
        let mut read = Read::new(&[]);
        let members: Vec<_> = (0..120).map(|i| format!("fixtureperson-{i}")).collect();
        let roles = members
            .iter()
            .map(|member| {
                (
                    member.clone(),
                    json!({"admin": false, "name": "desk", "age": 20, "team": "blue"}),
                )
            })
            .collect::<serde_json::Map<_, _>>();
        push(
            &mut read,
            "GET",
            "https://shop.test/api/roles",
            None,
            Some(json!({
                "members": members,
                "roles": roles,
            })),
        );
        push(
            &mut read,
            "GET",
            "https://shop.test/api/balances",
            None,
            Some(json!({
                "members": ["blueboat", "redkite"],
                "balances": {"blueboat": 5, "redkite": 7, "greenleaf": 9},
                "item": {"name": "name", "price": "sale"},
                "record": {"name": "label", "quantity": 3},
            })),
        );
        let brief = read.finish("fixture".into());
        let json = serde_json::to_string(&brief).unwrap();
        let text = describe_site_brief(&brief);
        for value in ["fixtureperson", "blueboat", "redkite", "greenleaf"] {
            assert!(
                !json.contains(value) && !text.contains(value),
                "{value}: {text}"
            );
        }
        for field in [
            "roles.{key}.admin",
            "balances.{key}",
            "item.name",
            "item.price",
        ] {
            assert!(
                json.contains(field) && text.contains(field),
                "{field}: {text}"
            );
        }
        assert!(brief.gaps[&Gap::FieldsOmitted] > 0);
    }

    #[test]
    fn site_brief_separates_graphql_document_ids_and_query_hashes() {
        for kind in ["documentId", "id", "query"] {
            for in_url in [false, true] {
                let mut read = Read::new(&[]);
                read.site = Some(Url::parse("https://shop.test").unwrap());
                let hashes = ["a".repeat(64), "b".repeat(64)];
                for (name, hash) in ["Prices", "Stock"].into_iter().zip(&hashes) {
                    let mut fields = serde_json::Map::new();
                    fields.insert(kind.into(), json!(hash));
                    if kind != "query" {
                        fields.insert("operationName".into(), json!(name));
                    }
                    let mut url = Url::parse("https://shop.test/graphql").unwrap();
                    if in_url {
                        url.query_pairs_mut().extend_pairs(
                            fields
                                .iter()
                                .map(|(key, value)| (key, value.as_str().unwrap())),
                        );
                    }
                    push(
                        &mut read,
                        "GET",
                        url.as_str(),
                        (!in_url).then_some(Value::Object(fields)),
                        Some(json!({hash: 2})),
                    );
                }
                if kind == "query" {
                    push(
                        &mut read,
                        "GET",
                        &format!("https://{}.shop.test/echo", hashes[0]),
                        None,
                        None,
                    );
                }
                let brief = read.finish("fixture".into());
                let operations = brief.endpoints.iter().filter(|e| e.path == "/graphql");
                assert_eq!(
                    operations.clone().map(|e| e.operation).collect::<Vec<_>>(),
                    [Some(1), Some(2)],
                    "{kind}, in query string: {in_url}"
                );
                if kind != "query" {
                    assert_eq!(
                        operations
                            .map(|e| e.operation_name.as_deref())
                            .collect::<Vec<_>>(),
                        [Some("Prices"), Some("Stock")]
                    );
                }
                let json = serde_json::to_string(&brief).unwrap();
                let text = describe_site_brief(&brief);
                for hash in &hashes {
                    assert!(!json.contains(hash) && !text.contains(hash));
                }
            }
        }
    }

    #[test]
    fn site_brief_distinguishes_same_named_graphql_operations() {
        let mut read = Read::new(&[]);
        for (index, request) in [
            json!({"query": "query Search($limit: Int) { products(limit: $limit, page: 1) { id } }", "variables": {"limit": 1}}),
            json!({"query": "query Search($limit: Int) { products(limit: $limit, page: 2) { id } }", "variables": {"limit": 2}}),
            json!({"query": "query Search { users { email } }"}),
            json!({"operationName": "Search", "extensions": {"persistedQuery": {"sha256Hash": "first-hash"}}}),
            json!({"operationName": "Search", "extensions": {"persistedQuery": {"sha256Hash": "second-hash"}}}),
            json!({"operationName": "Search", "variables": {}, "documentId": "a".repeat(32)}),
            json!({"operationName": "Search", "variables": {}, "documentId": "b".repeat(32)}),
        ].into_iter().enumerate() {
            push(
                &mut read,
                "POST",
                "https://shop.test/graphql",
                Some(request),
                None,
            );
            if index == 1 {
                read.exchanges.last_mut().unwrap().status = Some(201);
            }
        }
        let brief = read.finish("fixture".into());
        assert_eq!(brief.endpoints.len(), 6, "{brief:?}");
        assert_eq!(brief.endpoints[0].statuses, [200, 201]);
        for (index, endpoint) in brief.endpoints.iter().enumerate() {
            assert_eq!(endpoint.operation, Some(index as u32 + 1));
            assert_eq!(endpoint.operation_name.as_deref(), Some("Search"));
        }
    }

    #[test]
    fn site_brief_hides_hosts_containing_credentials_ignoring_dns_case() {
        let mut read = Read::new(&[]);
        read.site = Some(Url::parse("https://quietcanary.shop.test").unwrap());
        read.values.header("cookie", "sid=QuietCanary");
        read.known
            .push(Redactor::from_values(["TypedCanary"].into_iter()).unwrap());
        for host in ["cdn-quietcanary.shop.test", "cdn-typedcanary.shop.test"] {
            push(
                &mut read,
                "GET",
                &format!("https://{host}/items"),
                None,
                None,
            );
        }
        let brief = read.finish("fixture".into());
        assert!(
            brief
                .endpoints
                .iter()
                .all(|e| e.origin.as_deref() == Some("[redacted]")),
            "{brief:?}"
        );
        assert_eq!(
            serde_json::to_value(&brief).unwrap()["origin"],
            "[redacted]"
        );
        assert!(
            describe_site_brief(&brief)
                .starts_with("<<<untrusted-page-content nonce=fixture origin=[redacted]>>>")
        );
    }

    #[test]
    fn site_brief_keeps_cross_origin_host_also_seen_as_a_value() {
        let mut read = Read::new(&[]);
        read.site = Some(Url::parse("https://shop.test").unwrap());
        push(
            &mut read,
            "GET",
            "https://static.shop.test/items",
            None,
            Some(json!({"cdn": "static.shop.test"})),
        );
        let brief = read.finish("fixture".into());
        assert_eq!(
            brief.endpoints[0].origin.as_deref(),
            Some("https://static.shop.test")
        );
    }

    /// An id under an ordinary name is no credential: it is part of a public
    /// host here, and a response full of such values must not use up the
    /// credential limit, which hides every name.
    #[test]
    fn site_brief_learns_no_credentials_from_ordinary_parameters_and_fields() {
        let mut read = Read::new(&[]);
        read.site = Some(Url::parse("https://shop.test").unwrap());
        let rows: Vec<_> = (0..5_000).map(|i| format!("2026-01-01T{i}Z")).collect();
        push(
            &mut read,
            "POST",
            "https://app7k2m9x-dsn.search.test/query?application=app7k2m9x",
            Some(json!({"application": "app7k2m9x"})),
            Some(json!({"updated": rows})),
        );
        let brief = read.finish("fixture".into());
        assert_eq!(
            brief.endpoints[0].origin.as_deref(),
            Some("https://app7k2m9x-dsn.search.test")
        );
        assert!(!brief.gaps.contains_key(&Gap::CredentialLimitReached));
    }

    #[test]
    fn site_brief_keeps_record_names_that_match_values() {
        let url = Url::parse("https://example.test/items?sort=price&order=sort").unwrap();
        let mut values = Values::default();
        values.url(&url);
        let payload =
            Payload::json(br#"{"price":"sale","currency":"USD"}"#, &mut values, true).unwrap();
        let names = Names {
            values: &values,
            known: None,
        };
        let mut withheld = 0;
        let mut query = BTreeSet::new();
        names.parameters(&url, &mut query, &mut withheld);
        let mut fields = Fields::default();
        fields.add_before(&payload, &names, &mut withheld, Instant::now() + READ_TIME);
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
        fields.add_before(
            &payload.expect("body under 256 KiB"),
            &names,
            &mut 0,
            Instant::now() + READ_TIME,
        );
        assert_eq!(fields.finish().len(), 64);
    }

    #[test]
    fn site_brief_keeps_digit_bearing_field_names() {
        let mut values = Values::default();
        let payload = Payload::json(
            br#"{"address1":"street","oauth2":true,"utf8":1}"#,
            &mut values,
            true,
        )
        .unwrap();
        let names = Names {
            values: &values,
            known: None,
        };
        let mut fields = Fields::default();
        fields.add_before(&payload, &names, &mut 0, Instant::now() + READ_TIME);
        let fields: Vec<_> = fields
            .finish()
            .into_iter()
            .map(|field| field.field)
            .collect();
        assert_eq!(fields, ["address1", "oauth2", "utf8"]);
    }

    /// A list under a credential name holds credentials. Of an object there,
    /// such as a session with its user, only what looks like one is learned.
    #[test]
    fn site_brief_redacts_credentials_inside_lists_and_objects() {
        let mut read = Read::new(&[]);
        push(
            &mut read,
            "POST",
            "https://shop.test/login",
            Some(json!({
                "password": ["quietcredential", 87654321],
                "token": {"value": "k7Qz-91xTe", "plan": "business"},
            })),
            None,
        );
        for name in ["quietcredential", "87654321", "k7Qz-91xTe", "business"] {
            let url = format!("https://shop.test/api/v{name}");
            push(&mut read, "GET", &url, None, None);
        }
        let brief = read.finish("fixture".into());
        let paths: BTreeSet<_> = brief.endpoints.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(
            paths,
            BTreeSet::from(["/login", "/api/{id}", "/api/vbusiness"])
        );
    }

    #[test]
    fn site_brief_redacts_numeric_credentials() {
        let mut read = Read::new(&[]);
        push(
            &mut read,
            "POST",
            "https://shop.test/login",
            Some(json!({
                "pin": 12345678, "key": 31415926, "password_count": 24681357,
                "token_expiry": 13572468, "proof": {"otp": 4321, "pin": 1}
            })),
            Some(json!({"address1": "street"})),
        );
        let paths = [
            "/api/v12345678",
            "/form/v31415926",
            "/api/v24681357",
            "/api/v13572468",
            "/api/v4321",
            "/api/v.4321",
            "/api/v1",
            "/api/v.1",
        ];
        for path in paths {
            push(
                &mut read,
                "GET",
                &format!("https://shop.test{path}"),
                None,
                None,
            );
        }
        let brief = read.finish("fixture".into());
        assert_eq!(
            brief
                .endpoints
                .iter()
                .map(|e| e.path.as_str())
                .collect::<Vec<_>>(),
            [
                "/login",
                "/api/{id}",
                "/form/{id}",
                paths[2],
                paths[3],
                paths[4],
                paths[6],
                paths[7],
            ]
        );
        assert!(
            brief.endpoints[0]
                .response
                .iter()
                .any(|f| f.field == "address1")
        );
    }

    #[test]
    fn site_brief_names_graphql_operations() {
        let mut read = Read::new(&[Capability::Traffic]);
        let body =
            br#"{"operationName":"ItemDetails","query":"query ItemDetails { item { id } }"}"#;
        let request = Payload::json(body, &mut read.values, false);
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
            graphql::operation(query, None).unwrap().name.as_deref(),
            Some("ItemDetails")
        );
        let fragment_first = "fragment Info on Item { id } query ItemDetails { item { ...Info } }";
        assert_eq!(
            graphql::operation(fragment_first, None)
                .unwrap()
                .name
                .as_deref(),
            Some("ItemDetails")
        );
        let persisted = br#"{"operationName":"ItemDetails","extensions":{"persistedQuery":{"sha256Hash":"body-value"}}}"#;
        assert_eq!(
            Payload::json(persisted, &mut Values::default(), false)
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
        observed.changed(&Access::Host, "t1", Err(()));
        observed.opened(&Access::Agent, "t1".into(), None);
        assert!(matches!(&observed.scopes["t1"].before_mix, Some(Ok(None))));
        observed.closed("t1");
        assert!(observed.tabs.is_empty());
        assert_eq!(observed.dropped, 1);
    }

    #[test]
    fn site_brief_keeps_fragments_only_for_own_unmixed_tabs() {
        let mut observed = Observations::default();
        let commit = |tab: &str| Event::NavigationCommitted {
            tab: tab.into(),
            url: "https://shop.test/#access_token=quietcredential".into(),
        };
        observed.event(&commit("t1"), false);
        observed.opened(&Access::Agent, "t1".into(), None);
        observed.event(&commit("t1"), false);
        let kept = observed.fragments["t1"].as_ref().ok().unwrap();
        assert_eq!(kept.values.len(), 1);
        assert_eq!(kept.bytes, "quietcredential".len());
        // The agent's own evidence outlives a handover; later pages add none.
        let later = Event::NavigationCommitted {
            tab: "t1".into(),
            url: "https://shop.test/#access_token=othercredential".into(),
        };
        observed.event(&later, true);
        observed.event(&later, false);
        let own = observed.own_fragments(&Access::Agent);
        assert_eq!(own.len(), 1);
        let kept = own[0].as_ref().ok().unwrap();
        assert_eq!(kept.values, HashSet::from(["quietcredential".to_owned()]));
        let other = Access::Paired("other".into());
        assert!(observed.own_fragments(&other).is_empty());

        observed.event(&commit("t2"), true);
        observed.event(&commit("t2"), false);
        assert!(!observed.fragments.contains_key("t2"));
        observed.opened(&Access::Host, "t3".into(), None);
        observed.event(&commit("t3"), false);
        assert!(!observed.fragments.contains_key("t3"));

        observed.event(&commit("t4"), false);
        observed.closed("t4");
        assert!(!observed.fragments.contains_key("t4"));
        observed.event(&commit("t5"), false);
        observed.browser_ended();
        assert!(observed.fragments.is_empty());
    }

    /// Hosted engines can have a brief too: no stream leaves its events out.
    #[test]
    fn site_brief_sees_the_navigations_of_every_stream() {
        let stream = crate::Stream::new();
        lock(&stream.brief).opened(&Access::Agent, "t1".into(), None);
        stream.send(Event::NavigationCommitted {
            tab: "t1".into(),
            url: "https://shop.test/#access_token=quietcredential".into(),
        });
        let observed = lock(&stream.brief);
        assert_eq!(observed.tabs[0].pages.len(), 1);
        assert_eq!(observed.own_fragments(&Access::Agent).len(), 1);
    }

    /// Whoever holds the tabs' lock may wait for one whose holder sends an
    /// event, and so waits for the brief.
    #[test]
    fn a_secret_workflow_waits_for_the_tabs_without_the_brief() {
        let Typing { stream, tabs, .. } = &Typing::new();
        let redactor = Redactor::from_values(["fixturesecret"].into_iter()).unwrap();
        let held = lock(tabs);
        std::thread::scope(|s| {
            s.spawn(|| drop(stream.secret_workflow(&Access::Agent, "t1", &redactor, true)));
            // Long enough for the thread to wait for the tabs.
            std::thread::sleep(Duration::from_millis(100));
            let free = stream.brief.try_lock().is_ok();
            drop(held);
            assert!(free, "the brief stayed locked");
        });
    }

    /// A workspace's stream and tabs, and what they know of a secret an
    /// agent's workflow typed.
    struct Typing {
        stream: Arc<crate::Stream>,
        tabs: Arc<std::sync::Mutex<crate::tab_lifecycle::Tabs>>,
        redactor: Arc<Redactor>,
    }

    impl Typing {
        fn new() -> Self {
            let stream = crate::Stream::new();
            let tabs = Arc::default();
            stream.follow(&tabs);
            stream.start_feed(1);
            let redactor = Redactor::from_values(["fixturesecret"].into_iter()).unwrap();
            Self {
                stream,
                tabs,
                redactor,
            }
        }

        fn workflow(&self, tab: &str) -> crate::SecretWorkflow<'_> {
            let running = (self.stream).secret_workflow(&Access::Agent, tab, &self.redactor, true);
            running.unwrap()
        }

        /// The lifecycle of tab `x` knows of `event`; the stream does not yet.
        fn record(&self, event: clast_browser_engine::TabLifecycleEvent) {
            lock(&self.tabs).record("x".into(), event);
        }

        fn close_comes_through(&self) {
            let closed = Event::TabClosed { tab: "x".into() };
            self.stream.feed(1, closed, false);
        }

        /// Whether a traffic reply about `tab` hides the secret.
        fn traffic_hides(&self, tab: &str) -> bool {
            let mut reply = Reply::Console(ConsoleLog {
                messages: vec![ConsoleMessage {
                    level: Level::Info,
                    text: Untrusted {
                        origin: "https://shop.test".into(),
                        nonce: String::new(),
                        text: "sent fixturesecret".into(),
                    },
                    url: None,
                }],
                missed_events: false,
            });
            self.stream.tab_secrets.hide(tab, &[], &mut reply);
            !format!("{reply:?}").contains("fixturesecret")
        }

        /// Whether the agent's brief hides it.
        fn brief_hides(&self) -> bool {
            let mut read = Read::new(&[]);
            lock(&self.stream.brief).redact_workflows(&Access::Agent, &mut read);
            let url = "https://shop.test/api/fixturesecret";
            push(&mut read, "GET", url, None, None);
            let brief = read.finish("fixture".into());
            !describe_site_brief(&brief).contains("fixturesecret")
        }

        fn hides(&self) -> (bool, bool) {
            (self.traffic_hides("x"), self.brief_hides())
        }
    }

    /// #1030: a window lends a tab again under the id it had, and the close
    /// of the earlier one comes through only then.
    #[test]
    fn a_late_close_keeps_what_was_typed_in_the_reopened_tab() {
        use clast_browser_engine::TabLifecycleEvent::{Closed, Opened};
        let typing = Typing::new();
        typing.record(Opened);
        assert_eq!(typing.hides(), (false, false));
        drop(typing.workflow("x"));
        assert_eq!(typing.hides(), (true, true));

        typing.record(Closed(Person));
        assert_eq!(typing.hides(), (true, true), "until the close is recorded");
        typing.record(Opened);
        assert_eq!(typing.hides(), (false, false), "another tab");
        drop(typing.workflow("x"));
        typing.close_comes_through();
        assert_eq!(typing.hides(), (true, true));

        typing.record(Closed(Person));
        typing.close_comes_through();
        assert_eq!(typing.hides(), (false, false));
    }

    /// A workflow that waits while its tab is closed goes on in the tab that
    /// opened under the same id, and types there.
    #[test]
    fn a_workflow_that_outlives_its_tab_stays_hidden_in_the_reopened_one() {
        use clast_browser_engine::TabLifecycleEvent::{Closed, Opened};
        for close_is_late in [true, false] {
            let typing = Typing::new();
            typing.record(Opened);
            let running = typing.workflow("x");
            typing.record(Closed(Person));
            if !close_is_late {
                typing.close_comes_through();
            }
            typing.record(Opened);
            if close_is_late {
                typing.close_comes_through();
            }
            assert_eq!(typing.hides(), (true, true));
            drop(running);
            assert_eq!(typing.hides(), (true, true), "it typed there");

            let running = typing.workflow("x");
            typing.record(Closed(Person));
            typing.close_comes_through();
            drop(running);
            assert_eq!(typing.hides(), (false, false), "no tab is left");
        }
    }

    /// The answer to a person's close can be handled after the window lent
    /// the tab again.
    #[test]
    fn a_close_answered_late_leaves_the_reopened_tab_open() {
        use clast_browser_engine::TabLifecycleEvent::{Closed, Opened};
        let typing = Typing::new();
        typing.record(Opened);
        typing.record(Closed(Client));
        typing.record(Opened);
        drop(typing.workflow("x"));
        lock(&typing.tabs).closed_by_person("x");
        typing.close_comes_through();
        assert!(lock(&typing.tabs).is_open("x"));
        assert_eq!(typing.hides(), (true, true));
    }

    /// A close that a lag behind the engine dropped, of a tab nobody claimed.
    #[tokio::test]
    async fn a_lag_releases_what_was_typed_in_tabs_that_closed() {
        use clast_browser_engine::{Context as _, EVENT_BUFFER};
        let typing = Typing::new();
        let context = Arc::new(clast_browser_engine_fake::FakeContext::default());
        crate::tab_lifecycle::Tabs::observe(&typing.tabs, &*context, 1, 0);
        let from = context.events().unwrap();
        let kept = context.open_tab(None).await.unwrap();
        let gone = context.open_tab(None).await.unwrap();
        for tab in [&kept, &gone] {
            drop(typing.workflow(&tab.0));
        }
        // The close, then enough loads to push it out of the engine's
        // buffer, all before the forwarder reads anything.
        context.close_tab(&gone).await.unwrap();
        for i in 0..EVENT_BUFFER {
            let url = format!("http://a/{i}");
            context.navigate(&kept, &url).await.unwrap();
        }
        let briefed = || lock(&typing.stream.brief).workflows.len();
        assert_eq!((typing.traffic_hides(&gone.0), briefed()), (true, 2));

        let pipe = crate::Pipe {
            context: Arc::downgrade(&context),
            to: typing.stream.clone(),
            feed: (1, 0),
            nonce: String::new(),
        };
        let task = tokio::spawn(pipe.run(from));
        let released = async {
            while (typing.traffic_hides(&gone.0), briefed()) != (false, 1) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        let released = tokio::time::timeout(Duration::from_secs(5), released).await;
        task.abort();
        released.expect("the closed tab's secret goes");
        assert!(typing.traffic_hides(&kept.0));
    }

    #[test]
    fn site_brief_keeps_fragments_past_the_held_tabs_and_marks_cut_urls() {
        let mut observed = Observations::default();
        let commit = |url: String| Event::NavigationCommitted {
            tab: "first".into(),
            url,
        };
        let long = "x".repeat(MAX_URL);
        observed.opened(&Access::Agent, "first".into(), None);
        let callback = "https://shop.test/#access_token=quietcredential";
        observed.event(&commit(callback.into()), false);
        for index in 0..TABS_HELD {
            observed.opened(&Access::Agent, format!("t{index}"), None);
        }
        assert!(observed.tabs.iter().all(|tab| tab.client != "first"));
        let own = observed.own_fragments(&Access::Agent);
        assert!(matches!(own.as_slice(), [Ok(_)]));
        observed.event(&commit(format!("data:text/html,{long}")), false);
        assert!(observed.fragments["first"].is_ok());
        observed.event(&commit(format!("https://shop.test/?state={long}")), false);
        assert!(observed.fragments["first"].is_err());
    }

    #[test]
    fn site_brief_withholds_names_after_fragment_evidence_overflows() {
        let mut observed = Observations::default();
        observed.keep_fragment(
            "t1",
            &format!("access_token={}", "x".repeat(MAX_CREDENTIAL_TEXT + 1)),
        );
        assert!(observed.fragments.is_empty());
        for index in 0..=MAX_FRAGMENT_BYTES / 256 {
            let value = format!("{index:04x}{}", "x".repeat(252));
            observed.keep_fragment("t1", &format!("access_token={value}"));
        }
        let mut read = Read::new(&[]);
        read.fragment_credentials(observed.fragments.remove("t1").unwrap());
        push(
            &mut read,
            "GET",
            "https://shop.test/api/catalog",
            None,
            None,
        );
        let brief = read.finish("fixture".into());
        assert_eq!(brief.endpoints[0].path, "/{id}/{id}");
        assert_eq!(brief.gaps.get(&Gap::RedactionEvidenceUnavailable), Some(&1));
    }

    #[test]
    fn site_brief_tab_selection_is_not_a_page_action() {
        // The dispatcher checks ownership only for operations classified here.
        assert_eq!(action_kind(&Op::SelectTab { tab: "t1".into() }), None);
    }

    #[test]
    fn site_brief_workflow_secret_overflow_hides_names_until_close() {
        let mut observed = Observations::default();
        let large = "x".repeat((2 << 20) + 1);
        let redactor = Redactor::from_values([large.as_str()].into_iter()).unwrap();
        observed.opened(&Access::Agent, "t1".into(), None);
        observed.secret_workflow(&Access::Host, "t1", &redactor);
        assert!(observed.workflows.is_empty());

        observed.secret_workflow(&Access::Agent, "t1", &redactor);
        let mut read = Read::new(&[]);
        observed.redact_workflows(&Access::Agent, &mut read);
        assert!(read.values.redaction_incomplete);

        observed.closed("t1");
        assert!(!observed.scopes.contains_key("t1"));
        let mut read = Read::new(&[]);
        observed.redact_workflows(&Access::Agent, &mut read);
        assert!(!read.values.redaction_incomplete);
    }

    #[test]
    fn site_brief_workflow_evidence_is_per_caller_and_released_on_close_and_exit() {
        let mut observed = Observations::default();
        let caller = Access::Paired("fixture-grant".into());
        let redactor = Redactor::from_values(["fixturesecret"].into_iter()).unwrap();
        let known = |observed: &Observations, access: &Access| {
            let mut read = Read::new(&[]);
            observed.redact_workflows(access, &mut read);
            assert!(!read.values.redaction_incomplete);
            read.known.len()
        };
        // More tabs than the brief observes.
        for index in 0..=TABS_HELD {
            observed.secret_workflow(&caller, &format!("t{index}"), &redactor);
        }
        assert_eq!(known(&observed, &caller), TABS_HELD + 1);
        assert_eq!(known(&observed, &Access::Agent), 0);

        observed.closed("t0");
        assert_eq!(known(&observed, &caller), TABS_HELD);
        observed.browser_ended();
        assert_eq!(known(&observed, &caller), 0);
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
                response: Payload::json(
                    Value::Object(body).to_string().as_bytes(),
                    &mut read.values,
                    true,
                ),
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
            text.contains("Text limit reached. Omitted")
                && text.contains(" endpoints")
                && text.contains("fields_omitted=")
                && !text.contains("clast-browser")
                && !text.contains("--json"),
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
                response: Payload::json(body.to_string().as_bytes(), &mut read.values, true),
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
    fn site_brief_finishes_with_a_full_credential_budget() {
        let mut read = full_credential_budget();
        read.site = parse_url("https://example.test/");
        read.known
            .extend(Redactor::passwords(&["typedfixture".into()]));
        read.known
            .extend(Redactor::from_values(["workflowfixture"].into_iter()));
        for index in 0..MAX_REQUESTS {
            let url = format!("https://example.test/api/catalog?filter={index}");
            push(&mut read, "GET", &url, None, None);
        }
        let brief = read.finish("fixture".into());
        assert_eq!(brief.origin.as_deref(), Some("https://example.test"));
        assert_eq!(brief.endpoints[0].path, "/api/catalog");
        assert!(!brief.gaps.contains_key(&Gap::CredentialLimitReached));
    }

    fn full_credential_budget() -> Read<'static> {
        let mut read = Read::new(&[]);
        for index in 0..16_384 {
            read.values
                .header("Cookie", &format!("session={index:04x}{}", "x".repeat(60)));
        }
        assert!(!read.values.credentials_overflow);
        read
    }

    #[test]
    fn site_brief_fails_closed_when_credentials_overflow() {
        let mut read = full_credential_budget();
        let beyond_limit = "quietspillover";
        read.values
            .header("Cookie", &format!("session={beyond_limit}"));
        let names = Names {
            values: &read.values,
            known: None,
        };
        let url = Url::parse("https://example.test/api/resource").unwrap();
        assert!(!names.safe("resource"));
        assert_eq!(names.path(&url, 0), "/{id}/{id}");
        assert!(!names.selector("main a"));
        push(
            &mut read,
            "GET",
            &format!("https://example.test/api/v{beyond_limit}"),
            None,
            None,
        );
        let brief = read.finish("fixture".into());
        assert_eq!(brief.gaps.get(&Gap::CredentialLimitReached), Some(&1));
        assert!(!describe_site_brief(&brief).contains(beyond_limit));
        assert!(
            !serde_json::to_string(&brief)
                .unwrap()
                .contains(beyond_limit)
        );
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
        let response = Payload::json(body.to_string().as_bytes(), &mut read.values, true);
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
            graphql::operation(r#"{ list(id: 1, name: "secret", note: "") { id } }"#, None)
                .unwrap();
        let literal_two = graphql::operation(
            r#"{ list(id: 222, name: "a different value", note: "") { id } }"#,
            None,
        )
        .unwrap();
        let different = graphql::operation("{ distinct { id } }", None).unwrap();
        assert_eq!(literal_one, literal_two);
        assert_ne!(literal_one, different);
    }
}
