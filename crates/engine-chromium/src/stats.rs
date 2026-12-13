//! What the browser's processes cost: CPU from `SystemInfo.getProcessInfo`
//! deltas, memory from `/proc/<pid>/smaps_rollup` on Linux and
//! `proc_pid_rusage` on macOS.

use std::time::{Duration, Instant};

use clast_browser_engine::{ProcessStats, Result};
use serde_json::{Value, json};

use crate::cdp::Cdp;

/// How long CPU time is sampled for.
const SAMPLE: Duration = Duration::from_secs(1);

pub(crate) async fn processes(cdp: &Cdp) -> Result<Vec<ProcessStats>> {
    let before = cpu_times(cdp).await?;
    let started = Instant::now();
    tokio::time::sleep(SAMPLE).await;
    let after = cpu_times(cdp).await?;
    let elapsed = started.elapsed().as_secs_f64();
    Ok(after
        .into_iter()
        .map(|(pid, kind, cpu)| ProcessStats {
            cpu_percent: Some(cpu_percent(&before, pid, &kind, cpu, elapsed)),
            memory_bytes: memory(pid),
            pid,
            kind,
        })
        .collect())
}

/// Percent of one core (above 100 on several) a process used since
/// `before`. One that started during the sample spent all its time in it.
fn cpu_percent(before: &[(u32, String, f64)], pid: u32, kind: &str, cpu: f64, secs: f64) -> f64 {
    let was = before.iter().find(|(p, k, _)| *p == pid && k == kind);
    (cpu - was.map_or(0.0, |w| w.2)).max(0.0) / secs * 100.0
}

/// Each process's pid, type and CPU seconds so far.
async fn cpu_times(cdp: &Cdp) -> Result<Vec<(u32, String, f64)>> {
    let reply = cdp
        .call(None, "SystemInfo.getProcessInfo", json!({}))
        .await
        .map_err(crate::engine)?;
    Ok(parse_process_info(&reply))
}

fn parse_process_info(reply: &Value) -> Vec<(u32, String, f64)> {
    let mut seen = std::collections::HashSet::new();
    reply
        .get("processInfo")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|p| {
            let pid = u32::try_from(p.get("id")?.as_u64()?).ok()?;
            let kind = p.get("type")?.as_str()?.to_owned();
            let time = p.get("cpuTime")?.as_f64()?;
            seen.insert(pid).then_some((pid, kind, time))
        })
        .collect()
}

/// Linux: `Pss` plus `SwapPss`, so shared pages count in part and the
/// processes' figures add up. `None` for a process this user cannot read.
#[cfg(not(target_os = "macos"))]
pub fn memory(pid: u32) -> Option<u64> {
    parse_smaps_rollup(&std::fs::read_to_string(format!("/proc/{pid}/smaps_rollup")).ok()?)
}

/// macOS: the physical footprint, Activity Monitor's "Memory". `None` for
/// a process this user cannot read.
#[cfg(target_os = "macos")]
pub fn memory(pid: u32) -> Option<u64> {
    let pid = libc::c_int::try_from(pid).ok()?;
    let mut info = std::mem::MaybeUninit::<libc::rusage_info_v2>::zeroed();
    // SAFETY: `info` is a `rusage_info_v2`, the struct the V2 flavor fills.
    let read =
        unsafe { libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V2, info.as_mut_ptr().cast()) };
    // SAFETY: zero is a valid `rusage_info_v2`, and a successful call filled it.
    (read == 0).then(|| unsafe { info.assume_init() }.ri_phys_footprint)
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
fn parse_smaps_rollup(text: &str) -> Option<u64> {
    let kib = |key: &str| {
        text.lines().find_map(|line| {
            let value = line.strip_prefix(key)?.strip_prefix(':')?;
            value.trim().strip_suffix("kB")?.trim().parse::<u64>().ok()
        })
    };
    Some((kib("Pss")? + kib("SwapPss").unwrap_or(0)) * 1024)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_pss_and_swapped_pss() {
        let text = "55d0-7ffd ---p 00000000 00:00 0 [rollup]\n\
                    Rss:              100 kB\n\
                    Pss:               40 kB\n\
                    Pss_Anon:          10 kB\n\
                    SwapPss:            2 kB\n";
        assert_eq!(parse_smaps_rollup(text), Some(42 * 1024));
        assert_eq!(parse_smaps_rollup("Rss: 1 kB\n"), None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn reads_a_processs_footprint_on_macos() {
        assert!(memory(std::process::id()).is_some_and(|b| b > 0));
        assert_eq!(memory(u32::MAX), None, "no such process");
    }

    #[test]
    fn cpu_is_the_share_of_one_core_over_the_sample() {
        let before = [(7, "renderer".to_owned(), 1.0)];
        assert_eq!(cpu_percent(&before, 7, "renderer", 1.5, 1.0), 50.0);
        assert_eq!(cpu_percent(&before, 7, "renderer", 3.0, 1.0), 200.0);
        assert_eq!(cpu_percent(&before, 9, "renderer", 0.25, 1.0), 25.0, "new");
        assert_eq!(cpu_percent(&before, 7, "GPU", 0.1, 0.5), 20.0, "pid reused");
    }

    #[test]
    fn reads_each_process() {
        let reply = json!({"processInfo": [
            {"type": "browser", "id": 7, "cpuTime": 0.5},
            {"type": "renderer", "id": 9, "cpuTime": 1.25},
            {"type": "renderer", "id": 9, "cpuTime": 1.25},
            {"type": "broken"},
        ]});
        assert_eq!(
            parse_process_info(&reply),
            vec![(7, "browser".into(), 0.5), (9, "renderer".into(), 1.25)]
        );
    }
}
