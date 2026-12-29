//! The network a private test tab is on (#623).

use serde::{Deserialize, Serialize};

/// What an [`Op::EmulateNetwork`](crate::Op::EmulateNetwork) puts a tab on, in
/// place of what it was on before.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkConditions {
    pub state: NetworkState,
    /// How long each request waits for its answer at least, for `slow`.
    #[serde(
        default,
        deserialize_with = "crate::present",
        skip_serializing_if = "Option::is_none"
    )]
    pub latency_ms: Option<u32>,
    /// Kilobits (1000 bits) per second, for `slow`; without it no limit.
    #[serde(
        default,
        deserialize_with = "crate::present",
        skip_serializing_if = "Option::is_none"
    )]
    pub download_kbps: Option<u32>,
    #[serde(
        default,
        deserialize_with = "crate::present",
        skip_serializing_if = "Option::is_none"
    )]
    pub upload_kbps: Option<u32>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetworkState {
    /// The computer's own network.
    #[default]
    Online,
    Offline,
    /// Slower than that by at least one of the limits.
    Slow,
}

pub const MAX_LATENCY_MS: u32 = 60_000;
pub const MAX_KBPS: u32 = 10_000_000;

impl NetworkConditions {
    pub fn is_online(self) -> bool {
        self.state == NetworkState::Online
    }

    /// These conditions, or what is wrong with them.
    pub fn checked(self) -> Result<Self, String> {
        let limits = [
            ("latency_ms", self.latency_ms, MAX_LATENCY_MS),
            ("download_kbps", self.download_kbps, MAX_KBPS),
            ("upload_kbps", self.upload_kbps, MAX_KBPS),
        ];
        let mut given = limits.iter().filter(|(_, value, _)| value.is_some());
        if self.state != NetworkState::Slow {
            return match given.next() {
                Some((name, ..)) => Err(format!("{name} goes only with slow")),
                None => Ok(self),
            };
        }
        if given.next().is_none() {
            return Err("slow needs latency_ms, download_kbps or upload_kbps".into());
        }
        for (name, value, most) in limits {
            if value.is_some_and(|value| value == 0 || value > most) {
                return Err(format!("{name} must be 1 to {most}"));
            }
        }
        Ok(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Op;
    use serde_json::json;

    #[test]
    fn emulate_network_reads_each_state_and_refuses_what_cannot_be() {
        for good in [
            json!({ "state": "online" }),
            json!({ "state": "offline" }),
            json!({ "state": "slow", "latency_ms": 400 }),
            json!({ "state": "slow", "latency_ms": 60_000, "download_kbps": 1, "upload_kbps": 10_000_000 }),
        ] {
            let mut wire = json!({ "op": "emulate_network", "tab": "t1" });
            let fields = good.as_object().unwrap().clone();
            wire.as_object_mut().unwrap().extend(fields);
            let op: Op = serde_json::from_value(wire.clone()).unwrap();
            let Op::EmulateNetwork { network, .. } = &op else {
                panic!("{op:?}");
            };
            assert_eq!(network.checked(), Ok(*network));
            assert_eq!(serde_json::to_value(&op).unwrap(), wire);
        }
        for bad in [
            json!({}),
            json!({ "state": "fast" }),
            json!({ "state": "slow" }),
            json!({ "state": "slow", "latency_ms": null }),
            json!({ "state": "slow", "latency_ms": -1 }),
            json!({ "state": "slow", "latency_ms": 60_001 }),
            json!({ "state": "slow", "download_kbps": 0 }),
            json!({ "state": "slow", "upload_kbps": 10_000_001 }),
            json!({ "state": "offline", "latency_ms": 5 }),
            json!({ "state": "online", "download_kbps": 5 }),
        ] {
            let read = serde_json::from_value::<NetworkConditions>(bad.clone());
            assert!(read.is_err() || read.unwrap().checked().is_err(), "{bad}");
        }
    }
}
