//! The gauge samples the app and service locally until details request engine stats.
use std::collections::{HashMap, HashSet};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use clast_browser_sdk::{Endpoint, ProcessStats, Stats};
use gpui::{Context, div, prelude::*, px, relative};
use gpui_component::{
    Selectable as _,
    button::{Button, ButtonVariants as _},
};

use super::{Shell, sessions::SessionCommand, sidebar_hint, theme};
use crate::sessions::{POLL_EVERY, size};

#[derive(Default)]
pub(super) struct UsageUi {
    pub(super) open: bool,
    pub(super) reading: Option<Reading>,
    pub(super) detail: Option<Reading>,
}

impl UsageUi {
    fn reading(&self) -> Option<&Reading> {
        self.detail
            .as_ref()
            .filter(|reading| reading.engines.is_some() && fresh(reading.at))
            .or(self.reading.as_ref())
    }

    pub(super) fn stats_at(&self) -> Option<Instant> {
        self.detail.as_ref().map(|reading| reading.at)
    }
}

#[derive(Clone, Copy, Default)]
struct Cost {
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

    fn summary(self) -> String {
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
    sample: ProcessSample,
    at: Instant,
    cost: Cost,
}

#[derive(Clone, Copy)]
struct ProcessSample {
    start: u64,
    ticks: u64,
    wall: u64,
    memory: u64,
}

impl ProcessSample {
    fn read(pid: u32) -> Option<Self> {
        let info = usage_info(pid)?;
        // SAFETY: this clock takes no arguments and uses the same Mach ticks as rusage.
        #[allow(
            deprecated,
            reason = "use libc's Darwin clock alongside proc_pid_rusage"
        )]
        let wall = unsafe { libc::mach_absolute_time() };
        Some(Self {
            start: info.ri_proc_start_abstime,
            ticks: info.ri_user_time + info.ri_system_time,
            wall,
            memory: info.ri_phys_footprint,
        })
    }

    fn cost_since(self, before: Option<Self>) -> Cost {
        let cpu = before
            .filter(|old| old.start == self.start && self.wall > old.wall)
            .and_then(|old| {
                Some(
                    100. * self.ticks.checked_sub(old.ticks)? as f64
                        / (self.wall - old.wall) as f64,
                )
            });
        Cost {
            cpu,
            memory: Some(self.memory),
        }
    }
}

// Several windows can refresh the same processes. Reuse recent samples
// instead of measuring the tiny interval between two windows' requests.
static COUNTERS: LazyLock<Mutex<HashMap<u32, Counter>>> = LazyLock::new(Default::default);

#[derive(Clone, Copy)]
pub(super) struct Process {
    pid: u32,
    start: u64,
}

impl Process {
    pub(super) fn identify(pid: u32) -> Option<Self> {
        if pid <= 1 || pid == std::process::id() {
            return None;
        }
        Some(Self {
            pid,
            start: usage_info(pid)?.ri_proc_start_abstime,
        })
    }
}

fn usage_info(pid: u32) -> Option<libc::rusage_info_v2> {
    let mut info = std::mem::MaybeUninit::<libc::rusage_info_v2>::zeroed();
    // SAFETY: the output buffer matches the selected Darwin flavor.
    if unsafe { libc::proc_pid_rusage(pid as i32, libc::RUSAGE_INFO_V2, info.as_mut_ptr().cast()) }
        != 0
    {
        return None;
    }
    // SAFETY: the kernel filled the buffer on success.
    Some(unsafe { info.assume_init() })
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
    let Some(sample) = ProcessSample::read(pid)
        .filter(|sample| expected.is_none_or(|start| start == sample.start))
    else {
        return Cost::default();
    };
    let cost = sample.cost_since(before.map(|old| old.sample));
    counters.insert(pid, Counter { sample, at, cost });
    cost
}

pub(super) struct Reading {
    at: Instant,
    app: Cost,
    service: Cost,
    engines: Option<Cost>,
    cores: Option<usize>,
}

pub(super) fn sample(service: Option<Process>) -> Reading {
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
pub(super) async fn sample_stats(endpoint: &Endpoint) -> Option<(Stats, Reading)> {
    let at = Instant::now();
    let pid = std::process::id();
    let before = ProcessSample::read(pid);
    let stats = endpoint.stats().await.ok()?;
    let app = ProcessSample::read(pid)
        .map(|after| after.cost_since(before))
        .unwrap_or_default();
    let reading = Reading::from_stats(&stats, pid, app, at);
    Some((stats, reading))
}

pub(super) fn fresh(at: Instant) -> bool {
    at.elapsed() <= POLL_EVERY * 2
}

fn age(at: Instant) -> String {
    let status = if fresh(at) { "" } else { "Stale · " };
    format!("{status}{}s ago", at.elapsed().as_secs())
}

fn coordinated(stats: &Stats) -> bool {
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

    fn total(&self) -> Cost {
        if !fresh(self.at) {
            return Cost::default();
        }
        Cost::sum([self.app, self.service].into_iter().chain(self.engines))
    }

    fn scope(&self) -> &'static str {
        if self.engines.is_some() {
            "Measured total · Partial"
        } else {
            "App and service · Partial"
        }
    }

    fn capacity(&self) -> Option<f64> {
        let cores = self.cores? as f64;
        Some((self.total().cpu? / cores).min(100.))
    }

    fn summary(&self) -> String {
        let share = self.capacity().map_or_else(
            || "unavailable".into(),
            |v| format!("{} of capacity", percent(v)),
        );
        let (app, service) = if fresh(self.at) {
            (self.app, self.service)
        } else {
            (Cost::default(), Cost::default())
        };
        format!(
            "Clast CPU · {share} · {}\nApp   {}\nService   {}\n100% per row = one core\n{}",
            age(self.at),
            app.summary(),
            service.summary(),
            self.scope()
        )
    }
}

fn engine_summary(stats: Option<&Stats>, at: Option<Instant>, hosted_firefox: bool) -> String {
    let (Some(stats), Some(at)) = (stats, at.filter(|at| fresh(*at))) else {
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

impl Shell {
    pub(super) fn toggle_usage(&mut self, cx: &mut Context<Self>) {
        if self.settings_open() || self.history_open() {
            return;
        }
        self.usage.open = !self.usage.open;
        if self.usage.open && self.connected {
            let _ = self.actions.try_send(SessionCommand::Stats.into());
        }
        cx.notify();
    }

    pub(super) fn usage_button(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let share = self.usage.reading().and_then(Reading::capacity);
        let label = share.map_or_else(
            || "—".into(),
            |v| {
                if v > 0. && v < 1. {
                    "<1%".into()
                } else {
                    format!("{v:.0}%")
                }
            },
        );
        let shell = cx.weak_entity();
        div()
            .id("usage-gauge")
            .debug_selector(|| "usage-gauge".to_owned())
            .flex_shrink_0()
            .when(!self.usage.open, |gauge| {
                gauge.tooltip(move |window, cx| {
                    let summary = shell
                        .upgrade()
                        .and_then(|shell| shell.read(cx).usage.reading().map(Reading::summary))
                        .unwrap_or_else(|| "Clast CPU and RAM unavailable".into());
                    sidebar_hint::toolbar(
                        &format!("{summary}\nClick or press ⌥⌘U for details"),
                        window,
                        cx,
                    )
                })
            })
            .child(
                Button::new("toggle-usage")
                    .ghost()
                    .selected(self.usage.open)
                    .w(px(76.))
                    .h(px(28.))
                    .px_1()
                    .tab_stop(true)
                    .accessibility_label(format!(
                        "Clast CPU {label} of capacity, partial. Toggle resource details"
                    ))
                    .child(
                        div()
                            .w(px(62.))
                            .flex()
                            .flex_col()
                            .gap(px(3.))
                            .child(
                                div()
                                    .flex()
                                    .justify_between()
                                    .text_size(theme::TEXT_XS)
                                    .child("CPU")
                                    .child(label),
                            )
                            .child(
                                div()
                                    .w_full()
                                    .h(px(3.))
                                    .rounded(theme::RADIUS_XS)
                                    .bg(theme::SURFACE_3)
                                    .when_some(share, |bar, value| {
                                        bar.child(
                                            div()
                                                .h_full()
                                                .w(relative(value as f32 / 100.))
                                                .bg(theme::INFO),
                                        )
                                    }),
                            ),
                    )
                    .on_click(cx.listener(|shell, _, _, cx| shell.toggle_usage(cx))),
            )
    }

    pub(super) fn usage_details(&self) -> impl IntoElement + use<> {
        let reading = self.usage.reading();
        let age_text = reading.map_or_else(|| "Waiting for a sample".into(), |r| age(r.at));
        let cores = reading.and_then(|r| r.cores).map_or_else(
            || "Capacity unavailable".into(),
            |n| format!("Capacity of {n} logical cores"),
        );
        let current = reading.filter(|r| fresh(r.at));
        let app = current.map(|r| r.app).unwrap_or_default();
        let service = current.map(|r| r.service).unwrap_or_default();
        let total = current.map(Reading::total).unwrap_or_default();
        let scope = reading.map_or("Measured usage", Reading::scope);
        let hosted_firefox = self
            .sessions
            .list
            .iter()
            .flatten()
            .any(|s| s.engine.as_deref() == Some("firefox"));
        let stats = self.fresh_stats();
        let engine = engine_summary(stats, self.usage.stats_at(), hosted_firefox);
        let legacy = stats.is_some_and(|stats| !coordinated(stats));
        let coverage = stats
            .filter(|stats| !stats.coverage_notes.is_empty())
            .map(|stats| stats.coverage_notes.join("\n"))
            .unwrap_or_else(|| "RAM is macOS physical footprint. WebKit system processes and unreported helpers are unavailable.".into());
        div()
            .id("usage-details")
            .debug_selector(|| "usage-details".to_owned())
            .flex()
            .flex_col()
            .gap_1()
            .px_4()
            .py_3()
            .bg(theme::SURFACE)
            .border_b_1()
            .border_color(theme::LINE)
            .text_size(theme::TEXT_SM)
            .text_color(theme::FG)
            .child(
                div()
                    .flex()
                    .justify_between()
                    .child("Clast resource usage")
                    .child(div().text_color(theme::FG_2).child(age_text)),
            )
            .child(format!("{scope}   ·   {}", total.summary()))
            .child(format!("App   ·   {}", app.summary()))
            .child(format!("Service   ·   {}", service.summary()))
            .child(div().mt_1().child(engine))
            .child(div().text_color(theme::FG_2).child(format!(
                "{cores}. CPU estimates use overlapping samples. 100% means one full core."
            )))
            .when(legacy, |details| {
                details.child(
                    div().text_color(theme::FG_2).child(
                        "Engine figures come from a separate sample on this service version.",
                    ),
                )
            })
            .child(div().text_color(theme::FG_2).child(
                "App includes in-process WebKit work. WebKit system processes are excluded.",
            ))
            .child(div().text_color(theme::FG_2).child(coverage))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert!(engine_summary(Some(&stats), Some(reading.at), true).contains("RAM unavailable"));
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
        let local = UsageUi {
            open: true,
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
        };
        assert_eq!(local.reading().and_then(Reading::capacity), Some(1.));
    }

    #[test]
    fn usage_open_panel_falls_back_to_local_after_a_stalled_request() {
        let ui = UsageUi {
            open: true,
            reading: Some(sample(None)),
            detail: Some(Reading {
                at: Instant::now() - POLL_EVERY * 3,
                engines: Some(Cost::default()),
                ..sample(None)
            }),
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
        let text = engine_summary(Some(&stats), Some(Instant::now()), false);
        assert!(text.contains("25.0%") && text.contains("3 KB"), "{text}");
        let text = engine_summary(Some(&stats), Some(Instant::now() - POLL_EVERY * 3), false);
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
            engine_summary(Some(&stats), Some(Instant::now()), false)
        };
        assert!(describe(serde_json::Value::Null).contains("No running"));
        let stats = serde_json::from_value(serde_json::json!({"sessions":[], "firefox_processes":[
            {"pid":3,"kind":"browser","cpu_percent":1.5}, {"pid":4,"kind":"host"}
        ]}))
        .unwrap();
        let firefox = engine_summary(Some(&stats), Some(Instant::now()), true);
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
