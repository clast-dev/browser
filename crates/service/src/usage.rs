//! Only count the service and processes reported by its running engines.
//! A shell can join its own sample locally without trusting a client PID.
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use super::{ProcessStats, SHARED, Stats};

#[cfg(unix)]
fn cpu_seconds() -> Option<f64> {
    let mut usage = std::mem::MaybeUninit::uninit();
    // SAFETY: getrusage writes one rusage on success.
    if unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: the call above succeeded.
    let usage = unsafe { usage.assume_init() };
    let seconds = |t: libc::timeval| t.tv_sec as f64 + t.tv_usec as f64 / 1e6;
    Some(seconds(usage.ru_utime) + seconds(usage.ru_stime))
}

/// Not read on Windows, so its usage shows as unknown.
#[cfg(windows)]
fn cpu_seconds() -> Option<f64> {
    None
}

pub(super) async fn service() -> ProcessStats {
    let pid = std::process::id();
    let start = Instant::now();
    let before = cpu_seconds();
    tokio::time::sleep(Duration::from_secs(1)).await;
    let cpu_percent = before
        .zip(cpu_seconds())
        .map(|(a, b)| (b - a).max(0.) * 100. / start.elapsed().as_secs_f64());
    ProcessStats {
        pid,
        kind: "service".into(),
        cpu_percent,
        memory_bytes: clast_browser_engine_chromium::process_memory(pid),
    }
}

// An engine may list the same helper for more than one workspace.
pub(super) fn record_owner(owners: &mut HashMap<u32, String>, pid: u32, key: &str) {
    owners
        .entry(pid)
        .and_modify(|owner| {
            if owner != key {
                *owner = SHARED.into();
            }
        })
        .or_insert_with(|| key.into());
}

pub(super) fn finish(
    stats: &mut Stats,
    owners: HashMap<u32, String>,
    incomplete: bool,
    webkit: bool,
    firefox: bool,
) {
    let mut seen = HashSet::new();
    seen.extend(stats.service.iter().map(|p| p.pid));
    let mut keep = |p: &ProcessStats| seen.insert(p.pid);
    if let Some(rows) = stats.browser.as_mut().and_then(|b| b.processes.as_mut()) {
        rows.retain(&mut keep);
    }
    stats.firefox_processes.retain(keep);
    for (pid, owner) in owners {
        if owner != SHARED
            && seen.contains(&pid)
            && stats.service.as_ref().is_none_or(|s| s.pid != pid)
            && let Some(s) = stats.sessions.iter_mut().find(|s| s.id == owner)
        {
            s.process_ids.push(pid);
        }
    }
    for session in &mut stats.sessions {
        session.process_ids.sort_unstable();
    }
    let missing = stats
        .measured_processes()
        .any(|p| p.cpu_percent.is_none() || p.memory_bytes.is_none());
    let notes = &mut stats.coverage_notes;
    notes.push(
        if cfg!(target_os = "macos") {
            "Memory is macOS physical footprint."
        } else if cfg!(target_os = "linux") {
            "Memory is Linux PSS plus SwapPss."
        } else {
            "The service does not read process memory on this platform."
        }
        .into(),
    );
    if stats.browser.is_some() {
        notes.push(
            "Engine totals cover reported processes only. Unlisted helpers are excluded.".into(),
        );
    }
    if incomplete {
        notes.push("An engine did not return its process list.".into());
    }
    if webkit {
        notes.push(
            "WebKit system processes lack a verified link to the app and are excluded.".into(),
        );
    }
    if firefox {
        notes.push("Unverified or exited Firefox processes are excluded.".into());
    }
    if missing {
        notes.push("Missing process values mean the OS or engine did not supply a counter.".into());
    }
    if stats.sessions.iter().any(|s| s.tabs.is_none()) {
        notes.push("A session did not report its tabs.".into());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_counter_does_not_hide_the_other_metric_or_count_a_shared_pid_twice() {
        let row = ProcessStats {
            pid: 7,
            kind: "renderer".into(),
            cpu_percent: None,
            memory_bytes: Some(40),
        };
        assert_eq!(ProcessStats::totals([&row, &row]), (None, Some(40)));
        assert_eq!(ProcessStats::totals([]), (None, None));
    }

    #[test]
    fn shared_rows_count_once_and_only_exclusive_costs_belong_to_a_workspace() {
        let mut stats: Stats = serde_json::from_value(serde_json::json!({
            "service":{"pid":10,"kind":"service"},
            "browser":{"engine":"chromium","processes":[
                {"pid":11,"kind":"renderer","memory_bytes":100},
                {"pid":11,"kind":"renderer","memory_bytes":100},
                {"pid":12,"kind":"browser"},
                {"pid":10,"kind":"helper"}
            ]},
            "firefox_processes":[{"pid":13,"kind":"host"},{"pid":13,"kind":"host"}],
            "sessions":[{"id":"w1"},{"id":"w2"}]
        }))
        .unwrap();
        let mut owners = HashMap::new();
        for (pid, key) in [(11, "w1"), (11, "w2"), (12, "w1"), (13, "w2"), (14, "w2")] {
            record_owner(&mut owners, pid, key);
        }
        finish(&mut stats, owners, true, true, true);
        assert_eq!(
            stats
                .measured_processes()
                .map(|p| p.pid)
                .collect::<Vec<_>>(),
            [10, 11, 12, 13]
        );
        assert_eq!(stats.browser.unwrap().processes.unwrap().len(), 2);
        assert_eq!(stats.firefox_processes.len(), 1);
        assert_eq!(stats.sessions[0].process_ids, [12]);
        assert_eq!(stats.sessions[1].process_ids, [13]);
        assert!(stats.coverage_notes.iter().any(|n| n.contains("WebKit")));
        assert!(stats.coverage_notes.iter().any(|n| n.contains("counter")));
    }
}
