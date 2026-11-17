//! Whole-process-tree memory and CPU time of the browsers under test.
//!
//! Linux: the sum of PSS (`/proc/PID/smaps_rollup`), which splits each shared
//! page between the processes that map it, so the sum counts it once.
//! macOS: the total physical footprint `footprint` reports for all the
//! processes together; it counts memory they share once.
//! CPU time is user plus system time of the processes alive at the sample.

use std::collections::{BTreeSet, HashMap};
use std::process::Command;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Sample {
    pub processes: usize,
    pub memory_bytes: u64,
    pub cpu_seconds: f64,
}

/// Measures `roots` and every process descended from them.
pub fn sample(roots: &[u32]) -> Result<Sample, String> {
    let pids = tree(roots)?;
    let list: Vec<u32> = pids.into_iter().collect();
    Ok(Sample {
        processes: list.len(),
        memory_bytes: memory(&list)?,
        cpu_seconds: cpu(&list)?,
    })
}

/// `roots` and every process descended from them.
pub fn tree(roots: &[u32]) -> Result<BTreeSet<u32>, String> {
    let out = run("ps", &["-axo", "pid=,ppid="])?;
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for line in out.lines() {
        let mut f = line.split_whitespace().map(str::parse::<u32>);
        if let (Some(Ok(pid)), Some(Ok(ppid))) = (f.next(), f.next()) {
            children.entry(ppid).or_default().push(pid);
        }
    }
    let mut seen = BTreeSet::new();
    let mut todo = roots.to_vec();
    while let Some(pid) = todo.pop() {
        if seen.insert(pid) {
            todo.extend(children.get(&pid).into_iter().flatten());
        }
    }
    Ok(seen)
}

/// Each live pid's start time (`ps -o lstart`), so a pid can be checked to
/// still name the same process before it is signalled: pids are reused.
pub fn start_times(pids: &BTreeSet<u32>) -> HashMap<u32, String> {
    if pids.is_empty() {
        return HashMap::new();
    }
    let list = pids
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",");
    // ps exits 1 when some pids are gone; the live ones are still listed.
    let out = Command::new("ps")
        .args(["-o", "pid=,lstart=", "-p", &list])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    out.lines()
        .filter_map(|l| {
            let (pid, start) = l.trim().split_once(' ')?;
            Some((pid.parse().ok()?, start.trim().to_owned()))
        })
        .collect()
}

#[cfg(target_os = "linux")]
fn memory(pids: &[u32]) -> Result<u64, String> {
    let mut total = 0;
    for pid in pids {
        let path = format!("/proc/{pid}/smaps_rollup");
        // A zombie's smaps_rollup reads empty: its memory is already gone.
        if let Some(text) = read_live(&path)?.filter(|t| !t.trim().is_empty()) {
            total += pss_kib(&text).ok_or_else(|| format!("no Pss line in {path}"))? * 1024;
        }
    }
    Ok(total)
}

#[cfg(target_os = "macos")]
fn memory(pids: &[u32]) -> Result<u64, String> {
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let file = dir.path().join("footprint.json");
    let mut args: Vec<String> = vec!["--noCategories".into(), "-j".into()];
    args.push(file.to_string_lossy().into_owned());
    for pid in pids {
        args.extend(["-p".into(), pid.to_string()]);
    }
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    run("footprint", &args)?;
    let json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&file).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
    json["total footprint"]
        .as_u64()
        .ok_or_else(|| "footprint JSON has no total footprint".into())
}

#[cfg(target_os = "linux")]
fn cpu(pids: &[u32]) -> Result<f64, String> {
    // SAFETY: sysconf has no preconditions.
    let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as f64;
    let mut total = 0.0;
    for pid in pids {
        let path = format!("/proc/{pid}/stat");
        if let Some(stat) = read_live(&path)? {
            total += stat_ticks(&stat).ok_or_else(|| format!("malformed {path}"))? as f64 / ticks;
        }
    }
    Ok(total)
}

/// A /proc file of a process that may have exited since the listing: gone
/// is `None`, any other error (such as a restricted /proc) fails the sample.
#[cfg(target_os = "linux")]
fn read_live(path: &str) -> Result<Option<String>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e)
            if e.kind() == std::io::ErrorKind::NotFound
                || e.raw_os_error() == Some(libc::ESRCH) =>
        {
            Ok(None)
        }
        Err(e) => Err(format!("{path}: {e}")),
    }
}

#[cfg(target_os = "macos")]
fn cpu(pids: &[u32]) -> Result<f64, String> {
    let list = pids
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",");
    // ps exits 1 when one of the processes is gone; its output still counts.
    let out = Command::new("ps")
        .args(["-o", "time=", "-p", &list])
        .output()
        .map_err(|e| format!("ps: {e}"))?;
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|l| ps_time(l.trim()).ok_or_else(|| format!("ps time {l:?}")))
        .sum()
}

fn run(program: &str, args: &[&str]) -> Result<String, String> {
    let out = Command::new(program)
        .args(args)
        .output()
        .map_err(|e| format!("{program}: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "{program} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// `Pss:` from smaps_rollup, in KiB.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn pss_kib(smaps_rollup: &str) -> Option<u64> {
    smaps_rollup
        .lines()
        .find_map(|l| l.strip_prefix("Pss:"))
        .and_then(|rest| rest.split_whitespace().next()?.parse().ok())
}

/// utime + stime + cutime + cstime from /proc/PID/stat. The children's times
/// cover only reaped children, which are no longer in the tree.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn stat_ticks(stat: &str) -> Option<u64> {
    // The command name (field 2) may contain spaces; fields after it are plain.
    let rest = stat.get(stat.rfind(')')? + 2..)?;
    let fields: Vec<&str> = rest.split_whitespace().collect();
    // rest starts at field 3; utime..cstime are fields 14..17.
    fields
        .get(11..15)?
        .iter()
        .map(|f| f.parse::<u64>().ok())
        .sum()
}

/// `ps -o time=` on macOS: `[[D-]H:]M:SS.cc`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn ps_time(text: &str) -> Option<f64> {
    let (days, clock) = match text.split_once('-') {
        Some((d, c)) => (d.parse::<f64>().ok()?, c),
        None => (0.0, text),
    };
    let secs = clock.split(':').try_fold(0.0, |acc, part| {
        Some(acc * 60.0 + part.parse::<f64>().ok()?)
    })?;
    Some(days * 86_400.0 + secs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_pss() {
        let text = "55d0-7ff [rollup]\nRss:    2048 kB\nPss:    1536 kB\nPss_Anon: 1 kB\n";
        assert_eq!(pss_kib(text), Some(1536));
    }

    #[test]
    fn parses_stat_with_spaces_in_the_name() {
        let stat = "42 (chrome (helper)) S 1 42 42 0 -1 4194560 100 0 0 0 7 3 2 1 20 0 1 0";
        assert_eq!(stat_ticks(stat), Some(13));
    }

    #[test]
    fn parses_ps_time() {
        assert_eq!(ps_time("0:01.25"), Some(1.25));
        assert_eq!(ps_time("2:03:04.50"), Some(7384.5));
        assert_eq!(ps_time("1-00:00:01.00"), Some(86_401.0));
        assert_eq!(ps_time("x"), None);
    }

    #[test]
    fn start_time_names_one_live_process() {
        let me = BTreeSet::from([std::process::id()]);
        let first = start_times(&me);
        assert_eq!(first.len(), 1);
        assert_eq!(first, start_times(&me));
        assert!(start_times(&BTreeSet::new()).is_empty());
    }

    #[test]
    fn measures_this_process() {
        let s = sample(&[std::process::id()]).unwrap();
        assert!(s.processes >= 1 && s.memory_bytes > 0);
    }
}
