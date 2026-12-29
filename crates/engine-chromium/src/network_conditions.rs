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

/// The conditions of what is under both.
pub(crate) fn strictest(a: NetworkConditions, b: NetworkConditions) -> NetworkConditions {
    let least = |a: Option<u32>, b: Option<u32>| a.into_iter().chain(b).min();
    match (a.state, b.state) {
        (NetworkState::Offline, _) | (_, NetworkState::Online) => a,
        (_, NetworkState::Offline) | (NetworkState::Online, _) => b,
        (NetworkState::Slow, NetworkState::Slow) => NetworkConditions {
            state: NetworkState::Slow,
            latency_ms: a.latency_ms.max(b.latency_ms),
            download_kbps: least(a.download_kbps, b.download_kbps),
            upload_kbps: least(a.upload_kbps, b.upload_kbps),
        },
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_strictest_conditions_have_the_worst_of_both() {
        let slow = |latency_ms, download_kbps, upload_kbps| NetworkConditions {
            state: NetworkState::Slow,
            latency_ms,
            download_kbps,
            upload_kbps,
        };
        let online = NetworkConditions::default();
        let offline = NetworkConditions {
            state: NetworkState::Offline,
            ..online
        };
        let (a, b) = (
            slow(Some(300), None, Some(80)),
            slow(None, Some(50), Some(90)),
        );
        for (one, other, both) in [
            (online, online, online),
            (online, a, a),
            (a, offline, offline),
            (online, offline, offline),
            (a, b, slow(Some(300), Some(50), Some(80))),
        ] {
            assert_eq!(strictest(one, other), both);
            assert_eq!(strictest(other, one), both);
        }
    }
}
