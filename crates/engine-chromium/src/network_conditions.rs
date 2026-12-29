//! A tab's network conditions (#623) in Chromium's terms. Each session takes
//! them for its own requests, and only with its `Network` domain enabled.

use clast_browser_engine::{NetworkConditions, NetworkState};
use serde_json::{Value, json};

pub(crate) const REQUESTS: &str = "Network.emulateNetworkConditionsByRule";

fn values(conditions: NetworkConditions) -> Value {
    // Chromium wants bytes, and -1 for no limit.
    let bytes = |kbps: Option<u32>| kbps.map_or(-1.0, |kbps| f64::from(kbps) * 125.0);
    json!({
        "offline": conditions.state == NetworkState::Offline,
        "latency": conditions.latency_ms.unwrap_or(0),
        "downloadThroughput": bytes(conditions.download_kbps),
        "uploadThroughput": bytes(conditions.upload_kbps),
    })
}

/// Puts the session's requests under `conditions`.
pub(crate) fn requests(conditions: NetworkConditions) -> (&'static str, Value) {
    let mut every = values(conditions);
    every["urlPattern"] = json!("");
    let matched = match conditions.is_online() {
        true => json!([]),
        false => json!([every]),
    };
    let params = json!({ "matchedNetworkConditions": matched });
    (REQUESTS, params)
}

/// Has `navigator` of the page say so, and that of what shares its process.
/// Not for a frame's own session: Chromium has the frames that different tabs
/// have of one site share a process, and those of other tabs would say so too.
pub(crate) fn navigator(conditions: NetworkConditions) -> (&'static str, Value) {
    ("Network.overrideNetworkState", values(conditions))
}
