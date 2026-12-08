use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Bounded, untrusted structural evidence for the current origin of an agent's
/// tab. Cross-origin endpoints carry their origin separately from their path.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SiteBrief {
    pub untrusted: bool,
    pub nonce: String,
    pub pages: Vec<String>,
    pub endpoints: Vec<BriefEndpoint>,
    pub actions: Vec<BriefAction>,
    pub elements: Vec<BriefElement>,
    pub gaps: BTreeMap<BriefGap, u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BriefEndpoint {
    /// Unknown for a script reference whose method was not seen.
    pub method: Option<String>,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    /// A brief-local number that distinguishes GraphQL operations on this path.
    pub operation: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_name: Option<String>,
    pub source: BriefSource,
    pub parameters: Vec<String>,
    pub statuses: Vec<u16>,
    pub request: Vec<BriefField>,
    pub response: Vec<BriefField>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BriefSource {
    Traffic,
    Script,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BriefField {
    /// A dotted field path. `[]` denotes an array item, `$` a root scalar or
    /// array, and `{key}` a withheld object key.
    pub field: String,
    pub types: Vec<BriefType>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum BriefType {
    Null,
    Boolean,
    Number,
    String,
    Array,
    Object,
    File,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BriefAction {
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Zero-based endpoint indexes, one entry per recorded request that
    /// started after this action and before the next recorded one in its tab.
    pub requests: Vec<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BriefElement {
    pub tab: String,
    pub selector: String,
    pub matches: u32,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum BriefGap {
    TabsOmitted,
    TabUnavailable,
    PagesOmitted,
    RequestsDropped,
    RequestsOmitted,
    StaticResourcesExcluded,
    OtherResourcesExcluded,
    RequestOriginUnavailable,
    StatusUnavailable,
    TrafficMissed,
    RequestBodyUnavailable,
    RequestDetailsUnavailable,
    ResponseBodyUnavailable,
    BodyBudgetExceeded,
    TimeLimitReached,
    DetailsUnsupported,
    BodiesUnsupported,
    ScriptsUnsupported,
    ScriptSourcesOmitted,
    ScriptEndpointsUnexercised,
    EndpointsOmitted,
    FieldsOmitted,
    NamesWithheld,
    ValueSampleFull,
    CredentialLimitReached,
    RedactionEvidenceUnavailable,
    ActionsOmitted,
    NoRecordedActions,
    UnattributedRequests,
    SelectorsUnsupported,
    SelectorsUnavailable,
    SelectorsOmitted,
    NoObservedSelectors,
}
