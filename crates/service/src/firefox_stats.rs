//! Sample the service's Firefox hosts and the trees rooted at the browser
//! PIDs they reported on their startup pipes.
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::{Duration, Instant};

use clast_browser_protocol::ProcessStats;

#[derive(Clone, Copy)]
struct Counter {
    parent: u32,
    start: u64,
    ticks: u64,
}

impl Counter {
    fn same_process(self, other: Self) -> bool {
        self.parent == other.parent && self.start == other.start
    }
}

fn counter(stat: &[u8]) -> Option<Counter> {
    // comm can contain spaces, parentheses and non-UTF-8 bytes.
    let end = stat.iter().rposition(|&b| b == b')')?;
    let mut fields = std::str::from_utf8(&stat[end + 1..])
        .ok()?
        .split_whitespace();
    if matches!(fields.next()?, "Z" | "X" | "x") {
        return None;
    }
    let parent = fields.next()?.parse().ok()?;
    let user = fields.nth(9)?.parse::<u64>().ok()?; // 14: utime
    let system = fields.next()?.parse::<u64>().ok()?;
    let start = fields.nth(6)?.parse().ok()?; // 22: starttime
    Some(Counter {
        parent,
        start,
        ticks: user.checked_add(system)?,
    })
}

fn read(procfs: &Path, pid: u32) -> Option<Counter> {
    counter(&std::fs::read(procfs.join(format!("{pid}/stat"))).ok()?)
}

fn memory(procfs: &Path, pid: u32) -> Option<u64> {
    let text = std::fs::read_to_string(procfs.join(format!("{pid}/smaps_rollup"))).ok()?;
    let kib = |key: &str| {
        text.lines().find_map(|line| {
            line.strip_prefix(key)?
                .split_whitespace()
                .next()?
                .parse::<u64>()
                .ok()
        })
    };
    kib("Pss:")?
        .checked_add(kib("SwapPss:").unwrap_or_default())?
        .checked_mul(1024)
}

#[derive(Clone, Copy)]
struct Pending {
    pid: u32,
    kind: &'static str,
    before: Counter,
}

fn owned(procfs: &Path, service: u32, hosts: &[(u32, Option<u32>)]) -> Vec<Pending> {
    let mut rows = Vec::new();
    let mut tree = Vec::new();
    let mut seen = HashSet::from([service]);
    for &(host, browser) in hosts {
        let Some(host_counter) = read(procfs, host).filter(|c| c.parent == service) else {
            continue;
        };
        if seen.insert(host) {
            rows.push(Pending {
                pid: host,
                kind: "host",
                before: host_counter,
            });
        }
        if let Some(pid) = browser
            && let Some(before) = read(procfs, pid)
            && before.parent == host
            && before.start >= host_counter.start
            && seen.insert(pid)
        {
            tree.push(Pending {
                pid,
                kind: "browser",
                before,
            });
        }
    }
    if tree.is_empty() {
        return rows;
    }

    // Each process can fork from any thread. Index PPIDs from process
    // stats once, then walk only the reported browsers' subtrees.
    let mut children = HashMap::<u32, Vec<Pending>>::new();
    if let Ok(entries) = std::fs::read_dir(procfs) {
        for entry in entries.flatten() {
            if let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse().ok())
                && let Some(before) = read(procfs, pid)
            {
                children.entry(before.parent).or_default().push(Pending {
                    pid,
                    kind: "descendant",
                    before,
                });
            }
        }
    }
    let mut index = 0;
    while let Some(parent) = tree.get(index).copied() {
        index += 1;
        if let Some(mut found) = children.remove(&parent.pid) {
            found.sort_unstable_by_key(|child| child.pid);
            tree.extend(found.into_iter().filter(|child| {
                child.before.start >= parent.before.start && seen.insert(child.pid)
            }));
        }
    }
    rows.extend(tree);
    rows
}

fn finish(
    procfs: &Path,
    service: u32,
    rows: Vec<Pending>,
    hz: libc::c_long,
    elapsed: impl Fn() -> f64,
) -> Vec<(u32, ProcessStats)> {
    // Check ancestors after their descendants, so an ancestor that dies,
    // moves or gets reused during the read invalidates its subtree.
    let measured: Vec<_> = rows
        .into_iter()
        .rev()
        .filter_map(|Pending { pid, kind, before }| {
            if !before.same_process(read(procfs, pid)?) {
                return None;
            }
            let memory_bytes = memory(procfs, pid);
            let after = read(procfs, pid)?;
            if !before.same_process(after) {
                return None;
            }
            let secs = elapsed();
            let cpu_percent = after
                .ticks
                .checked_sub(before.ticks)
                .filter(|_| hz > 0 && secs > 0.)
                .map(|ticks| 100. * ticks as f64 / hz as f64 / secs);
            Some((
                before.parent,
                ProcessStats {
                    pid,
                    kind: kind.into(),
                    cpu_percent,
                    memory_bytes,
                },
            ))
        })
        .collect();
    // Keep the host identity for workspace attribution, even several
    // generations below the browser. Parents precede children here.
    let mut verified = HashMap::new();
    measured
        .into_iter()
        .rev()
        .filter_map(|(parent, row)| {
            let host = if parent == service {
                row.pid
            } else {
                *verified.get(&parent)?
            };
            verified.insert(row.pid, host);
            Some((host, row))
        })
        .collect()
}

pub(super) async fn sample(hosts: &[(u32, Option<u32>)]) -> Vec<(u32, ProcessStats)> {
    if !cfg!(target_os = "linux") || hosts.is_empty() {
        return Vec::new();
    }
    let procfs = Path::new("/proc");
    let service = std::process::id();
    let hosts = hosts.to_vec();
    let rows = tokio::task::spawn_blocking(move || owned(procfs, service, &hosts))
        .await
        .unwrap_or_default();
    if rows.is_empty() {
        return Vec::new();
    }
    let at = Instant::now();
    tokio::time::sleep(Duration::from_secs(1)).await;
    // SAFETY: sysconf takes a constant and no pointers.
    #[cfg(unix)]
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    #[cfg(windows)]
    let hz = 0;
    tokio::task::spawn_blocking(move || {
        finish(procfs, service, rows, hz, || at.elapsed().as_secs_f64())
    })
    .await
    .unwrap_or_default()
}

#[test]
fn usage_reads_parent_and_tracks_process_start() {
    let stat = b"33 (my ) child\xff) S 22 5 6 7 8 9 10 11 12 13 140 15 16 17 18 19 20 21 222 23";
    let row = counter(stat).unwrap();
    assert_eq!((row.parent, row.ticks, row.start), (22, 155, 222));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_stat(procfs: &Path, pid: u32, parent: u32, start: u64, ticks: u64) {
        let directory = procfs.join(pid.to_string());
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(
            directory.join("stat"),
            format!(
                "{pid} (fx ) process) S {parent} 5 6 7 8 9 10 11 12 13 {ticks} 0 16 17 18 19 20 21 {start} 23"
            ),
        )
        .unwrap();
    }

    #[test]
    fn counts_the_owned_tree_once() {
        let fixture = tempfile::tempdir().unwrap();
        let procfs = fixture.path();
        for (pid, parent, start) in [
            (20, 10, 100),
            (21, 99, 100),
            (22, 10, 100),
            (30, 20, 110),
            (31, 21, 110),
            (32, 22, 110),
            (39, 20, 110),
            (40, 30, 120),
            (41, 40, 130),
            (42, 30, 105),
            (43, 99, 130),
        ] {
            write_stat(procfs, pid, parent, start, 1);
        }
        let hosts = [
            (20, None),
            (20, Some(30)),
            (20, Some(30)),
            (21, Some(31)),
            (22, Some(30)),
        ];
        let rows = owned(procfs, 10, &hosts);
        let rows = finish(procfs, 10, rows, 100, || 1.0);
        let mut identities = rows
            .iter()
            .map(|(host, row)| {
                assert_eq!(*host, if row.pid == 22 { 22 } else { 20 });
                (row.pid, row.kind.as_str())
            })
            .collect::<Vec<_>>();
        identities.sort_unstable();
        assert_eq!(
            identities,
            [
                (20, "host"),
                (22, "host"),
                (30, "browser"),
                (40, "descendant"),
                (41, "descendant"),
            ]
        );
    }

    #[test]
    fn drops_reused_and_detached_processes_and_their_subtrees() {
        let fixture = tempfile::tempdir().unwrap();
        let procfs = fixture.path();
        for (pid, parent) in [
            (20, 10),
            (21, 10),
            (30, 20),
            (31, 21),
            (40, 30),
            (41, 40),
            (42, 30),
            (43, 42),
            (44, 30),
            (45, 31),
        ] {
            write_stat(procfs, pid, parent, u64::from(pid), 1);
        }
        let rows = owned(procfs, 10, &[(20, Some(30)), (21, Some(31))]);
        write_stat(procfs, 21, 10, 200, 2);
        write_stat(procfs, 40, 30, 200, 2);
        write_stat(procfs, 42, 99, 42, 2);
        write_stat(procfs, 46, 30, 210, 2);
        let rows = finish(procfs, 10, rows, 100, || 1.0);
        assert_eq!(
            rows.iter().map(|(_, row)| row.pid).collect::<Vec<_>>(),
            [20, 30, 44]
        );
    }

    #[test]
    fn reports_proportional_memory_and_cpu_independently() {
        let fixture = tempfile::tempdir().unwrap();
        let procfs = fixture.path();
        write_stat(procfs, 20, 10, 100, 10);
        write_stat(procfs, 30, 20, 110, 10);
        std::fs::write(
            procfs.join("20/smaps_rollup"),
            "Rss: 100 kB\nPss: 40 kB\nSwapPss: 2 kB\n",
        )
        .unwrap();

        let rows = owned(procfs, 10, &[(20, Some(30))]);
        write_stat(procfs, 20, 10, 100, 5);
        write_stat(procfs, 30, 20, 110, 35);
        let rows = finish(procfs, 10, rows, 100, || 1.0);
        assert_eq!(
            (rows[0].1.cpu_percent, rows[0].1.memory_bytes),
            (None, Some(42 * 1024))
        );
        assert_eq!(
            (rows[1].1.cpu_percent, rows[1].1.memory_bytes),
            (Some(25.0), None)
        );
    }
}
