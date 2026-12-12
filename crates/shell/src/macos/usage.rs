//! The gauge measures the shell and its socket peer. Engine figures have a
//! different sampling interval and coverage, so they stay separate.
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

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
    pub(super) engine_at: Option<Instant>,
}

#[derive(Clone, Copy, Default)]
struct Cost {
    cpu: Option<f64>,
    memory: Option<u64>,
}

impl Cost {
    fn summary(self) -> String {
        let cpu = self.cpu.map_or_else(|| "unavailable".into(), percent);
        let memory = self.memory.map_or_else(|| "unavailable".into(), size);
        format!("CPU {cpu}   ·   RAM {memory}")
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
    start: u64,
    ticks: u64,
    wall: u64,
    at: Instant,
    cost: Cost,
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
        && expected.is_none_or(|start| start == last.start)
        && at.duration_since(last.at) < Duration::from_secs(1)
    {
        return last.cost;
    }
    let Some(info) = usage_info(pid)
        .filter(|info| expected.is_none_or(|start| start == info.ri_proc_start_abstime))
    else {
        return Cost::default();
    };
    let ticks = info.ri_user_time + info.ri_system_time;
    let start = info.ri_proc_start_abstime;
    // SAFETY: this clock takes no arguments and uses the same Mach ticks as rusage.
    #[allow(
        deprecated,
        reason = "use libc's Darwin clock alongside proc_pid_rusage"
    )]
    let wall = unsafe { libc::mach_absolute_time() };
    let cpu = before
        .filter(|old| old.start == start && wall > old.wall)
        .and_then(|old| {
            Some(100. * ticks.checked_sub(old.ticks)? as f64 / (wall - old.wall) as f64)
        });
    let cost = Cost {
        cpu,
        memory: Some(info.ri_phys_footprint),
    };
    counters.insert(
        pid,
        Counter {
            start,
            ticks,
            wall,
            at,
            cost,
        },
    );
    cost
}

pub(super) struct Reading {
    at: Instant,
    app: Cost,
    service: Cost,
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
        cores: std::thread::available_parallelism().ok().map(usize::from),
    }
}

fn age(at: Instant) -> String {
    let elapsed = at.elapsed();
    let status = if elapsed > POLL_EVERY * 2 {
        "Stale · "
    } else {
        ""
    };
    format!("{status}{}s ago", elapsed.as_secs())
}

impl Reading {
    fn capacity(&self) -> Option<f64> {
        if self.at.elapsed() > POLL_EVERY * 2 {
            return None;
        }
        let cores = self.cores? as f64;
        let cpu = match (self.app.cpu, self.service.cpu) {
            (Some(app), Some(service)) => app + service,
            (Some(value), None) | (None, Some(value)) => value,
            _ => return None,
        };
        Some((cpu / cores).min(100.))
    }

    fn summary(&self) -> String {
        let share = self.capacity().map_or_else(
            || "unavailable".into(),
            |v| format!("{} of capacity", percent(v)),
        );
        format!(
            "Clast CPU · {share} · {}\nApp   {}\nService   {}\n100% per row = one core\nPartial · excludes engines and helpers",
            age(self.at),
            self.app.summary(),
            self.service.summary()
        )
    }
}

fn engine_summary(
    stats: Option<&clast_browser_sdk::Stats>,
    at: Option<Instant>,
    hosted_firefox: bool,
) -> String {
    let (Some(stats), Some(at)) = (stats, at) else {
        return if hosted_firefox {
            "Firefox CPU, RAM and renderer unavailable"
        } else {
            "Engine CPU and RAM unavailable"
        }
        .into();
    };
    let mut lines = Vec::new();
    if let Some(browser) = &stats.browser {
        let (cpu, memory) = crate::sessions::process_totals(stats);
        let engine = crate::sessions::engine_name(Some(&browser.engine));
        lines.push(format!(
            "{engine}   ·   {}   ·   {}",
            Cost { cpu, memory }.summary(),
            age(at)
        ));
    }
    let rows = &stats.firefox_processes;
    if hosted_firefox || !rows.is_empty() {
        let cost = Cost {
            cpu: rows
                .iter()
                .filter_map(|row| row.cpu_percent)
                .reduce(|a, b| a + b),
            memory: rows
                .iter()
                .filter_map(|row| row.memory_bytes)
                .reduce(|a, b| a + b),
        };
        lines.push(format!(
            "Firefox · Partial · {} · Renderer unavailable · {}",
            cost.summary(),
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
        let share = self.usage.reading.as_ref().and_then(Reading::capacity);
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
                        .and_then(|shell| {
                            shell.read(cx).usage.reading.as_ref().map(Reading::summary)
                        })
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
        let reading = self.usage.reading.as_ref();
        let age_text = reading.map_or_else(|| "Waiting for a sample".into(), |r| age(r.at));
        let cores = reading.and_then(|r| r.cores).map_or_else(
            || "Capacity unavailable".into(),
            |n| format!("Capacity of {n} logical cores"),
        );
        let app = reading.map(|r| r.app).unwrap_or_default();
        let service = reading.map(|r| r.service).unwrap_or_default();
        let hosted_firefox = self
            .sessions
            .list
            .iter()
            .flatten()
            .any(|s| s.engine.as_deref() == Some("firefox"));
        let engine = engine_summary(
            self.sessions.stats.as_ref(),
            self.usage.engine_at,
            hosted_firefox,
        );
        div().id("usage-details").debug_selector(|| "usage-details".to_owned())
            .flex().flex_col().gap_1().px_4().py_3().bg(theme::SURFACE).border_b_1().border_color(theme::LINE)
            .text_size(theme::TEXT_SM).text_color(theme::FG)
            .child(div().flex().justify_between().child("Clast resource usage").child(div().text_color(theme::FG_2).child(age_text)))
            .child(format!("App   ·   {}", app.summary()))
            .child(format!("Service   ·   {}", service.summary()))
            .child(div().text_color(theme::FG_2).child(format!("Partial · App and service only · {cores}. 100% in a row means one full core. RAM is physical footprint.")))
            .child(div().mt_1().child(engine))
            .child(div().text_color(theme::FG_2).child("Engines are separate. WebKit and unreported helpers are unavailable."))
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
        assert_eq!(reading.capacity(), Some(21.875));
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
        assert!(firefox.contains("1.5%") && firefox.contains("Renderer unavailable"));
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
