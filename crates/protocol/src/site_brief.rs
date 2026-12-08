use std::collections::BTreeMap;

use serde::{Deserialize, Deserializer, Serialize, de::IntoDeserializer};

/// Bounded, untrusted structural evidence for the current origin of an agent's
/// tab. Cross-origin endpoints carry their origin separately from their path.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SiteBrief {
    pub untrusted: bool,
    pub nonce: String,
    /// The selected tab's origin, redacted when it contains a credential.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    pub pages: Vec<String>,
    pub endpoints: Vec<BriefEndpoint>,
    pub actions: Vec<BriefAction>,
    pub elements: Vec<BriefElement>,
    #[serde(deserialize_with = "gap_counts")]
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
    /// A source this client does not know yet, from a newer service.
    #[serde(other)]
    Unknown,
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
    /// A type this client does not know yet, from a newer service.
    #[serde(other)]
    Unknown,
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
    /// The combined count of gaps this client does not know yet.
    #[serde(other)]
    Unknown,
}

fn gap_counts<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<BriefGap, u64>, D::Error> {
    let mut counts = BTreeMap::<BriefGap, u64>::new();
    for (name, count) in BTreeMap::<String, u64>::deserialize(deserializer)? {
        let gap = BriefGap::deserialize(name.into_deserializer())?;
        let total = counts.entry(gap).or_default();
        *total = total.saturating_add(count);
    }
    Ok(counts)
}

#[cfg(test)]
mod tests {
    use crate::Reply;
    use serde_json::json;

    #[test]
    fn site_brief_decodes_newer_reply_variants() {
        let reply: Reply = serde_json::from_value(json!({
            "kind": "site_brief",
            "untrusted": true,
            "nonce": "fixture",
            "pages": [],
            "endpoints": [{
                "method": "GET",
                "path": "/items",
                "source": "new_source",
                "parameters": [],
                "statuses": [],
                "request": [],
                "response": [{"field": "item", "types": ["string", "new_type"]}]
            }],
            "actions": [],
            "elements": [],
            "gaps": {"future_first": 2, "future_second": 3, "tabs_omitted": 7}
        }))
        .unwrap();
        let json = serde_json::to_value(reply).unwrap();
        assert!(json.get("origin").is_none());
        assert_eq!(json["gaps"], json!({"unknown": 5, "tabs_omitted": 7}));
        assert_eq!(json["endpoints"][0]["source"], "unknown");
        assert_eq!(
            json["endpoints"][0]["response"][0]["types"],
            json!(["string", "unknown"])
        );
    }
}
