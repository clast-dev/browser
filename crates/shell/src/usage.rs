//! What the app, the service and the engines cost, as the usage screen shows
//! it. The app and the service are measured here; the engines' figures come
//! with the service's stats, which are read only while the details are open.
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use clast_browser_sdk::{Endpoint, Error, ProcessStats, Stats};

use crate::sessions::{POLL_EVERY, size};

mod indicator;
mod process;
pub(crate) use indicator::{Mode, Options, Trend};
pub(crate) use process::RAM;
use process::Sample;

/// What the app's own figures hold or leave out.
pub(crate) const APP_SCOPE: Option<&str> = if cfg!(target_os = "macos") {
    Some("App includes in-process WebKit work. WebKit system processes are excluded.")
} else if cfg!(windows) {
    Some("RAM of the app and the service is their working set, which the app reads itself.")
} else {
    None
};

/// What the figures cover, until the service says it itself.
pub(crate) const COVERAGE: &str = if cfg!(target_os = "macos") {
    "RAM is macOS physical footprint. WebKit system processes and unreported helpers are unavailable."
} else {
    "Unreported helpers are unavailable."
};

/// The last figures and how the person wants to see them.
#[derive(Default)]
pub(crate) struct Usage {
    /// The app and the service, measured here.
    pub reading: Option<Reading>,
    /// The last answer of the service, and the figures that came with it.
    pub stats: Option<Rc<Stats>>,
    pub detail: Option<Reading>,
    pub options: Options,
    pub trend: Trend,
}

impl Usage {
    pub fn disconnect(&mut self) {
        *self = Self {
            options: self.options,
            ..Self::default()
        };
    }

    pub fn record(&mut self, reading: Reading) {
        if self.options.history {
            self.trend.record(&reading);
        }
        self.reading = Some(reading);
    }

    /// Changes what `key` stands for; `false` for a key without a meaning.
    pub fn choose(&mut self, key: &str) -> bool {
        let options = &mut self.options;
        match key {
            "1" => options.mode = Mode::Cpu,
            "2" => options.mode = Mode::Memory,
            "3" => options.mode = Mode::Both,
            "h" => {
                options.history = !options.history;
                if options.history
                    && let Some(local) = &self.reading
                {
                    self.trend.record(local);
                }
            }
            "r" => *options = Options::default(),
            _ => return false,
        }
        if !options.history {
            self.trend = Trend::default();
        }
        true
    }

    pub fn reading(&self) -> Option<&Reading> {
        self.detail
            .as_ref()
            .filter(|reading| reading.engines.is_some() && fresh(reading.at))
            .or(self.reading.as_ref())
    }

    /// The service's last answer, unless it is too old, and its time.
    pub fn stats(&self) -> Option<(&Stats, Instant)> {
        let at = self.detail.as_ref()?.at;
        fresh(at).then_some((self.stats.as_deref()?, at))
    }
}

#[derive(Clone, Copy, Default)]
pub(crate) struct Cost {
    cpu: Option<f64>,
    memory: Option<u64>,
}

impl Cost {
    fn sum(costs: impl IntoIterator<Item = Self>) -> Self {
        // No running engine contributes zero. A missing counter on a
        // measured process makes only that metric unavailable.
        let zero = Self {
            cpu: Some(0.),
            memory: Some(0),
        };
        costs.into_iter().fold(zero, |sum, cost| Self {
            cpu: sum.cpu.zip(cost.cpu).map(|(a, b)| a + b),
            memory: sum
                .memory
                .zip(cost.memory)
                .and_then(|(a, b)| a.checked_add(b)),
        })
    }

    /// Takes from `other` what is missing here: the service on Windows does
    /// not know its own cost.
    fn or(self, other: Self) -> Self {
        Self {
            cpu: self.cpu.or(other.cpu),
            memory: self.memory.or(other.memory),
        }
    }

    pub fn summary(self) -> String {
        let cpu = self.cpu.map_or_else(|| "unavailable".into(), percent);
        let memory = self.memory.map_or_else(|| "unavailable".into(), size);
        format!("CPU {cpu}   ·   RAM {memory}")
    }
}

impl From<&ProcessStats> for Cost {
    fn from(process: &ProcessStats) -> Self {
        Self {
            cpu: process.cpu_percent,
            memory: process.memory_bytes,
        }
    }
}

fn percent(value: f64) -> String {
    if value > 0. && value < 0.1 {
        "<0.1%".into()
    } else {
        format!("{value:.1}%")
    }
}

struct Counter {
    sample: Sample,
    at: Instant,
    cost: Cost,
}

impl Sample {
    fn cost_since(self, before: Option<Self>) -> Cost {
        let cpu = before
            .filter(|old| old.start == self.start && self.wall > old.wall)
            .and_then(|old| {
                Some(100. * self.cpu.checked_sub(old.cpu)? as f64 / (self.wall - old.wall) as f64)
            });
        Cost {
            cpu,
            memory: self.memory,
        }
    }
}

// Several windows can refresh the same processes. Reuse recent samples
// instead of measuring the tiny interval between two windows' requests.
static COUNTERS: LazyLock<Mutex<HashMap<u32, Counter>>> = LazyLock::new(Default::default);

#[derive(Clone, Copy)]
pub(crate) struct Process {
    pid: u32,
    start: u64,
}

impl Process {
    /// Also starts its CPU measurement, so the next [`sample`] has a share.
    pub fn identify(pid: u32) -> Option<Self> {
        if pid <= 1 || pid == std::process::id() {
            return None;
        }
        let sample = Sample::read(pid)?;
        COUNTERS.lock().unwrap().entry(pid).or_insert(Counter {
            sample,
            at: Instant::now(),
            cost: sample.cost_since(None),
        });
        Some(Self {
            pid,
            start: sample.start,
        })
    }
}

fn measure(
    counters: &mut HashMap<u32, Counter>,
    pid: u32,
    expected: Option<u64>,
    at: Instant,
) -> Cost {
    let before = counters.get(&pid);
    if let Some(last) = before
        && expected.is_none_or(|start| start == last.sample.start)
        && at.duration_since(last.at) < Duration::from_secs(1)
    {
        return last.cost;
    }
    let Some(sample) =
        Sample::read(pid).filter(|sample| expected.is_none_or(|start| start == sample.start))
    else {
        return Cost::default();
    };
    let cost = sample.cost_since(before.map(|old| old.sample));
    counters.insert(pid, Counter { sample, at, cost });
    cost
}

pub(crate) struct Reading {
    pub at: Instant,
    pub app: Cost,
    pub service: Cost,
    engines: Option<Cost>,
    pub cores: Option<usize>,
}

pub(crate) fn sample(service: Option<Process>) -> Reading {
    let mut counters = COUNTERS.lock().unwrap();
    let at = Instant::now();
    counters.retain(|_, old| at.duration_since(old.at) <= POLL_EVERY * 3);
    let pid = std::process::id();
    Reading {
        at,
        app: measure(&mut counters, pid, None, at),
        service: service
            .map(|other| measure(&mut counters, other.pid, Some(other.start), at))
            .unwrap_or_default(),
        engines: None,
        cores: std::thread::available_parallelism().ok().map(usize::from),
    }
}

// The app brackets the RPC. Its interval includes the service's sample
// and the time to collect and send the reply.
pub(crate) async fn sample_stats(
    endpoint: &Endpoint,
    service: Option<Process>,
) -> Result<(Stats, Reading), Error> {
    let local = sample(service).service;
    let at = Instant::now();
    let pid = std::process::id();
    let before = Sample::read(pid);
    let stats = endpoint.stats().await?;
    let app = Sample::read(pid)
        .map(|after| after.cost_since(before))
        .unwrap_or_default();
    let mut reading = Reading::from_stats(&stats, pid, app, at);
    // Another service may have answered than the one measured before.
    let answered = stats.service.as_ref().map(|process| process.pid);
    if answered.is_some() && answered == service.map(|process| process.pid) {
        reading.service = reading.service.or(local);
    }
    Ok((stats, reading))
}

pub(crate) fn fresh(at: Instant) -> bool {
    at.elapsed() <= POLL_EVERY * 2
}

pub(crate) fn age(at: Instant) -> String {
    let status = if fresh(at) { "" } else { "Stale · " };
    format!("{status}{}s ago", at.elapsed().as_secs())
}

pub(crate) fn coordinated(stats: &Stats) -> bool {
    // Older services send neither field and sampled engines independently.
    stats.service.is_some() || !stats.coverage_notes.is_empty()
}

fn engine_rows(stats: &Stats, app_pid: u32) -> impl Iterator<Item = &ProcessStats> {
    let service_pid = stats.service.as_ref().map(|process| process.pid);
    stats
        .measured_processes()
        .filter(move |process| process.pid != app_pid && Some(process.pid) != service_pid)
}

impl Reading {
    fn from_stats(stats: &Stats, pid: u32, app: Cost, at: Instant) -> Self {
        Self {
            at,
            app,
            service: stats
                .service
                .as_ref()
                .filter(|process| process.pid != pid)
                .map(Cost::from)
                .unwrap_or_default(),
            engines: coordinated(stats).then(|| Cost::sum(engine_rows(stats, pid).map(Cost::from))),
            cores: std::thread::available_parallelism().ok().map(usize::from),
        }
    }

    pub fn total(&self) -> Cost {
        if !fresh(self.at) {
            return Cost::default();
        }
        Cost::sum([self.app, self.service].into_iter().chain(self.engines))
    }

    pub fn scope(&self) -> &'static str {
        if self.engines.is_some() {
            "Measured total · Partial"
        } else {
            "App and service · Partial"
        }
    }

    pub fn capacity(&self) -> Option<f64> {
        let cores = self.cores.filter(|n| *n > 0)? as f64;
        Some((self.total().cpu? / cores).min(100.))
    }

    pub fn summary(&self) -> String {
        let share = self.capacity().map_or_else(
            || "unavailable".into(),
            |v| format!("{} of capacity", percent(v)),
        );
        let (app, service) = if fresh(self.at) {
            (self.app, self.service)
        } else {
            (Cost::default(), Cost::default())
        };
        let ram = self
            .memory_share(*RAM)
            .map_or_else(|| "unavailable".into(), percent);
        format!(
            "Clast CPU · {share} · {}\nRAM · {ram} of physical memory\nApp   {}\nService   {}\n100% per row = one core\n{}",
            age(self.at),
            app.summary(),
            service.summary(),
            self.scope()
        )
    }
}

pub(crate) fn engine_summary(stats: Option<(&Stats, Instant)>, hosted_firefox: bool) -> String {
    let Some((stats, at)) = stats.filter(|(_, at)| fresh(*at)) else {
        return if hosted_firefox {
            "Firefox CPU and RAM unavailable"
        } else {
            "Engine CPU and RAM unavailable"
        }
        .into();
    };
    let mut lines = Vec::new();
    let browser_pids: HashSet<_> = stats
        .browser
        .iter()
        .flat_map(|browser| browser.processes.iter().flatten())
        .map(|process| process.pid)
        .collect();
    let (browser_rows, firefox_rows): (Vec<_>, Vec<_>) = engine_rows(stats, std::process::id())
        .partition(|process| browser_pids.contains(&process.pid));
    if let Some(browser) = &stats.browser {
        let (cpu, memory) = ProcessStats::totals(browser_rows);
        let engine = crate::sessions::engine_name(Some(&browser.engine));
        lines.push(format!(
            "{engine}   ·   {}   ·   {}",
            Cost { cpu, memory }.summary(),
            age(at)
        ));
    }
    if hosted_firefox || !firefox_rows.is_empty() {
        let (cpu, memory) = ProcessStats::totals(firefox_rows);
        lines.push(format!(
            "Firefox · Partial · {} · {}",
            Cost { cpu, memory }.summary(),
            age(at)
        ));
    }
    if lines.is_empty() {
        return format!("No running agent engine reported · {}", age(at));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_independent_shares_require_fresh_counters_and_valid_denominators() {
        let mut reading = Reading {
            at: Instant::now(),
            app: Cost {
                cpu: Some(360.),
                memory: Some(10),
            },
            service: Cost {
                cpu: Some(0.),
                memory: Some(0),
            },
            engines: None,
            cores: Some(4),
        };
        assert_eq!(reading.capacity(), Some(90.));
        assert_eq!(reading.memory_share(Some(100)), Some(10.));
        reading.app = Cost {
            cpu: Some(4.),
            memory: Some(90),
        };
        assert_eq!(reading.capacity(), Some(1.));
        assert_eq!(reading.memory_share(Some(100)), Some(90.));
        assert_eq!(reading.memory_share(None), None);
        assert_eq!(reading.memory_share(Some(0)), None);
        reading.cores = None;
        assert_eq!(reading.capacity(), None);
        assert_eq!(reading.memory_share(Some(100)), Some(90.));
        reading.at -= POLL_EVERY * 3;
        assert_eq!(reading.memory_share(Some(100)), None);
    }

    #[test]
    fn usage_history_only_collects_when_enabled_and_clears_on_disconnect() {
        let mut ui = Usage::default();
        let now = Instant::now();
        let local = || Reading {
            at: now,
            app: Cost {
                cpu: Some(50.),
                memory: None,
            },
            service: Cost {
                cpu: Some(0.),
                memory: None,
            },
            engines: None,
            cores: Some(2),
        };
        ui.record(local());
        assert!(ui.trend.slots(now).iter().all(|slot| *slot == [None; 2]));
        ui.options.history = true;
        ui.record(local());
        assert_eq!(ui.trend.slots(now).last(), Some(&[Some(25.), None]));
        ui.disconnect();
        assert!(ui.options.history);
        assert!(ui.trend.slots(now).iter().all(|slot| *slot == [None; 2]));
    }

    #[test]
    fn usage_scales_one_core_percentages_and_flags_partial_or_stale_samples() {
        let mut reading = Reading {
            at: Instant::now(),
            app: Cost {
                cpu: Some(175.),
                memory: Some(64 << 20),
            },
            service: Cost {
                cpu: Some(25.),
                memory: None,
            },
            engines: None,
            cores: Some(8),
        };
        assert_eq!(reading.capacity(), Some(25.));
        let summary = reading.summary();
        for expected in [
            "25.0% of capacity",
            "175.0%",
            "64 MB",
            "RAM unavailable",
            "Partial",
        ] {
            assert!(summary.contains(expected), "{summary}");
        }
        reading.service.cpu = None;
        assert_eq!(reading.capacity(), None);
        reading.at -= Duration::from_secs(30);
        assert_eq!(reading.capacity(), None);
        assert!(reading.summary().contains("Stale"));
        reading.at = Instant::now();
        reading.app.cpu = None;
        assert_eq!(reading.capacity(), None);
        assert!(reading.summary().starts_with("Clast CPU · unavailable"));
        assert_eq!(reading.summary().matches("CPU unavailable").count(), 2);
    }

    #[test]
    fn usage_totals_include_each_pid_once_and_preserve_legacy_scope() {
        let stats = serde_json::from_value(serde_json::json!({
            "sessions": [],
            "service": {"pid": 2, "kind": "service", "cpu_percent": 20.0, "memory_bytes": 2048},
            "browser": {"engine": "chromium", "processes": [
                {"pid": 1, "kind": "host", "cpu_percent": 10.0, "memory_bytes": 1024},
                {"pid": 2, "kind": "host", "cpu_percent": 20.0, "memory_bytes": 2048},
                {"pid": 3, "kind": "renderer", "cpu_percent": 40.0, "memory_bytes": 4096}
            ]},
            "firefox_processes": [
                {"pid": 3, "kind": "host", "cpu_percent": 40.0, "memory_bytes": 4096},
                {"pid": 4, "kind": "host", "cpu_percent": 2.0}
            ]
        }))
        .unwrap();
        let app = Cost {
            cpu: Some(5.),
            memory: Some(1024),
        };
        let mut reading = Reading::from_stats(&stats, 1, app, Instant::now());
        reading.cores = Some(8);
        assert_eq!(reading.capacity(), Some(8.375));
        assert_eq!(reading.total().memory, None);
        assert!(engine_summary(Some((&stats, reading.at)), true).contains("RAM unavailable"));
        assert_eq!(reading.scope(), "Measured total · Partial");
        let mut asleep = stats.clone();
        asleep.browser = None;
        asleep.firefox_processes.clear();
        let idle = Reading::from_stats(&asleep, 1, app, Instant::now());
        assert_eq!(idle.total().memory, Some(3072));
        assert_eq!(idle.total().cpu, Some(25.));
        reading.at -= POLL_EVERY * 3;
        assert_eq!(reading.capacity(), None);
        assert_eq!(reading.total().memory, None);

        let mut legacy = stats;
        legacy.service = None;
        let local = Usage {
            reading: Some(Reading {
                at: Instant::now(),
                app,
                service: Cost {
                    cpu: Some(3.),
                    memory: None,
                },
                engines: None,
                cores: Some(8),
            }),
            detail: Some(Reading::from_stats(&legacy, 1, app, Instant::now())),
            ..Usage::default()
        };
        assert_eq!(local.reading().and_then(Reading::capacity), Some(1.));
    }

    #[test]
    fn a_cost_the_service_does_not_know_is_measured_here() {
        let (reported, local) = (
            Cost {
                cpu: Some(3.),
                memory: None,
            },
            Cost {
                cpu: Some(9.),
                memory: Some(5),
            },
        );
        let service = reported.or(local);
        assert_eq!((service.cpu, service.memory), (Some(3.), Some(5)));
    }

    #[test]
    fn the_first_sample_after_finding_a_process_has_its_cpu_share() {
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", "usage::tests::sleeps"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let process = Process::identify(child.id()).expect("the child runs");
        std::thread::sleep(Duration::from_millis(1100));
        let service = sample(Some(process)).service;
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(service.cpu.is_some() && service.memory.is_some());
        assert!(
            sample(Some(process)).service.cpu.is_some(),
            "reused for 1 s"
        );
    }

    #[test]
    #[ignore = "the process that the test above measures"]
    fn sleeps() {
        std::thread::sleep(Duration::from_secs(10));
    }

    #[test]
    fn usage_open_panel_falls_back_to_local_after_a_stalled_request() {
        let ui = Usage {
            reading: Some(sample(None)),
            detail: Some(Reading {
                at: Instant::now() - POLL_EVERY * 3,
                engines: Some(Cost::default()),
                ..sample(None)
            }),
            ..Usage::default()
        };
        assert!(ui.reading().unwrap().engines.is_none());
    }

    #[test]
    fn usage_engine_rows_deduplicate_processes_and_expire() {
        let stats = serde_json::from_value(serde_json::json!({"sessions": [], "browser": {
            "engine": "chromium", "processes": [
                {"pid": 3, "kind": "browser", "cpu_percent": 20.0, "memory_bytes": 1024},
                {"pid": 3, "kind": "browser", "cpu_percent": 20.0, "memory_bytes": 1024},
                {"pid": 4, "kind": "renderer", "cpu_percent": 5.0, "memory_bytes": 2048}
            ]
        }}))
        .unwrap();
        let text = engine_summary(Some((&stats, Instant::now())), false);
        assert!(text.contains("25.0%") && text.contains("3 KB"), "{text}");
        let text = engine_summary(Some((&stats, Instant::now() - POLL_EVERY * 3)), false);
        assert!(
            text.contains("unavailable") && !text.contains('%'),
            "{text}"
        );
    }

    #[test]
    fn usage_does_not_invent_engine_costs_when_asleep_or_missing_fields() {
        let describe = |browser: serde_json::Value| {
            let stats =
                serde_json::from_value(serde_json::json!({"browser":browser,"sessions":[]}))
                    .unwrap();
            engine_summary(Some((&stats, Instant::now())), false)
        };
        assert!(describe(serde_json::Value::Null).contains("No running"));
        let stats = serde_json::from_value(serde_json::json!({"sessions":[], "firefox_processes":[
            {"pid":3,"kind":"browser","cpu_percent":1.5}, {"pid":4,"kind":"host"}
        ]}))
        .unwrap();
        let firefox = engine_summary(Some((&stats, Instant::now())), true);
        assert!(firefox.contains("CPU unavailable") && firefox.contains("RAM unavailable"));
        for name in ["webkit", "firefox", "chromium"] {
            let line = describe(serde_json::json!({"engine":name,"processes":[]}));
            assert!(
                line.contains("CPU unavailable") && line.contains("RAM unavailable"),
                "{line}"
            );
        }
        let line = describe(serde_json::json!({"engine":"chromium","processes":[
            {"pid":3,"kind":"browser","cpu_percent":128.0,"memory_bytes":65536},
            {"pid":4,"kind":"renderer","cpu_percent":12.0}
        ]}));
        assert!(
            line.contains("140.0%") && line.contains("RAM unavailable"),
            "{line}"
        );
    }
}
