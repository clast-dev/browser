//! Sample only the service's own Firefox hosts and the browser parents
//! reported on their startup pipes. Never enumerate or start renderers.
use std::time::{Duration, Instant};

use clast_browser_protocol::ProcessStats;

struct Counter {
    start: u64,
    ticks: u64,
}

fn counter(stat: &str, parent: u32) -> Option<Counter> {
    // comm can contain spaces and parentheses. The next field is 3 (state).
    let mut fields = stat.rsplit_once(')')?.1.split_whitespace();
    if fields.nth(1)?.parse::<u32>().ok()? != parent {
        return None;
    }
    let user = fields.nth(9)?.parse::<u64>().ok()?; // 14: utime
    let system = fields.next()?.parse::<u64>().ok()?;
    let start = fields.nth(6)?.parse().ok()?; // 22: starttime
    Some(Counter {
        start,
        ticks: user.checked_add(system)?,
    })
}

fn read(pid: u32, parent: u32) -> Option<Counter> {
    counter(
        &std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?,
        parent,
    )
}

fn memory(pid: u32) -> Option<u64> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/smaps_rollup")).ok()?;
    let kib = |key: &str| {
        text.lines().find_map(|line| {
            line.strip_prefix(key)?
                .split_whitespace()
                .next()?
                .parse::<u64>()
                .ok()
        })
    };
    Some((kib("Pss:")? + kib("SwapPss:").unwrap_or_default()) * 1024)
}

pub(super) async fn sample(hosts: &[(u32, Option<u32>)]) -> Vec<ProcessStats> {
    if !cfg!(target_os = "linux") || hosts.is_empty() {
        return Vec::new();
    }
    let mut rows = Vec::new();
    for &(host, browser) in hosts {
        let parent = std::process::id();
        if let Some(before) = read(host, parent) {
            rows.push((host, parent, "host", before));
            if let Some(pid) = browser
                && let Some(before) = read(pid, host)
            {
                rows.push((pid, host, "browser", before));
            }
        }
    }
    if rows.is_empty() {
        return Vec::new();
    }
    let at = Instant::now();
    tokio::time::sleep(Duration::from_secs(1)).await;
    // SAFETY: sysconf takes a constant and no pointers.
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    rows.into_iter()
        .filter_map(|(pid, parent, kind, before)| {
            let memory_bytes = memory(pid);
            let after = read(pid, parent)?;
            if before.start != after.start {
                return None;
            }
            let cpu_percent = after
                .ticks
                .checked_sub(before.ticks)
                .filter(|_| hz > 0)
                .map(|ticks| 100. * ticks as f64 / hz as f64 / at.elapsed().as_secs_f64());
            Some(ProcessStats {
                pid,
                kind: kind.into(),
                cpu_percent,
                memory_bytes,
            })
        })
        .collect()
}

#[test]
fn usage_reads_only_direct_children_and_tracks_process_start() {
    let stat = "33 (my ) child) S 22 5 6 7 8 9 10 11 12 13 140 15 16 17 18 19 20 21 222 23";
    assert!(counter(stat, 11).is_none());
    let row = counter(stat, 22).unwrap();
    assert_eq!((row.ticks, row.start), (155, 222));
}
