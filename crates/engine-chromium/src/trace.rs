//! Performance traces: a raw Chrome trace (trace event JSON) cut down to the
//! traced tab's processes, and its summary.
//!
//! Chromium records a page target's trace with the browser and GPU processes
//! as well, and those can carry other tabs' URLs, including other contexts'.
//! Only the renderer processes of the tab's frames stay, found from
//! `TracingStartedInBrowser` and the frame commits and process starts after it.

use std::collections::{HashMap, HashSet};

use clast_browser_engine::{
    Contributor, LoadTimings, LongTask, MAX_CONTRIBUTORS, MAX_LONG_TASKS, TraceSummary,
};
use serde_json::Value;
use serde_json::value::RawValue;

/// A main-thread task at least this long is a long task (RAIL, Long Tasks API).
const LONG_TASK_US: f64 = 50_000.0;

/// Longest function name or URL copied into a summary, in bytes; both are
/// page-controlled and the summary is one reply line.
const MAX_TEXT: usize = 2048;

/// Events whose arguments the summary reads; every other event's are skipped.
const READ_ARGS: &[&str] = &[
    "TracingStartedInBrowser",
    "FrameCommittedInBrowser",
    "ProcessReadyInBrowser",
    "thread_name",
    "navigationStart",
    "domContentLoadedEventEnd",
    "loadEventEnd",
    "firstContentfulPaint",
    "largestContentfulPaint::Candidate",
    "FunctionCall",
    "EvaluateScript",
];

struct Event<'a> {
    raw: &'a RawValue,
    name: String,
    cat: String,
    ph: String,
    pid: i64,
    tid: i64,
    /// Microseconds, like the trace.
    ts: f64,
    dur: f64,
    args: Value,
}

impl Event<'_> {
    fn end(&self) -> f64 {
        self.ts + self.dur
    }

    fn data_str(&self, key: &str) -> Option<&str> {
        self.args
            .pointer(&format!("/data/{key}"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    }

    /// Work DevTools shows (script, style, layout, paint, parsing), as
    /// opposed to the scheduler's own wrapper slices around it.
    fn is_work(&self) -> bool {
        self.name != "RunTask"
            && self
                .cat
                .split(',')
                .any(|c| c.ends_with("devtools.timeline") || c == "v8.execute")
    }

    fn frame(&self) -> Option<&str> {
        self.args.get("frame").and_then(Value::as_str)
    }
}

/// The tab's part of `trace` as trace event JSON, and its summary.
pub fn process(trace: &str) -> Result<(String, TraceSummary), String> {
    let raw = event_list(trace)?;
    let mut events = raw.into_iter().map(parse).collect::<Result<Vec<_>, _>>()?;
    events.sort_by(|a, b| a.ts.total_cmp(&b.ts));
    close_slices(&mut events);

    let tab = TabProcesses::find(&events)?;
    let kept: Vec<&Event> = events.iter().filter(|e| tab.keeps(e)).collect();
    let mut out = String::from("{\"traceEvents\":[");
    for (i, e) in kept.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(e.raw.get());
    }
    out.push_str("]}");

    let end = kept.iter().map(|e| e.end()).fold(tab.start, f64::max);
    let summary = TraceSummary {
        duration_ms: (end - tab.start) / 1000.0,
        load: load_timings(&kept, &tab),
        incomplete: tab.lacks_a_process(&kept),
        ..main_thread(&kept, tab.start)
    };
    Ok((out, summary))
}

/// Turns begin/end pairs (`B`, `E`) into complete slices (`X`), so the
/// summary reads one kind. Chromium writes a slice still open when the trace
/// stops as a `B` with no `E`, such as the task of a click that the trace
/// stopped right after; such a slice ends at the last event on its thread,
/// which it contains because a thread runs one task at a time. `events` are
/// sorted by time.
fn close_slices(events: &mut [Event]) {
    let mut open: HashMap<(i64, i64), Vec<usize>> = HashMap::new();
    let mut last: HashMap<(i64, i64), f64> = HashMap::new();
    for i in 0..events.len() {
        let thread = (events[i].pid, events[i].tid);
        let end = last.entry(thread).or_insert(f64::MIN);
        *end = end.max(events[i].end());
        match events[i].ph.as_str() {
            "B" => open.entry(thread).or_default().push(i),
            "E" => {
                if let Some(b) = open.get_mut(&thread).and_then(Vec::pop) {
                    events[b].dur = events[i].ts - events[b].ts;
                    events[b].ph = "X".into();
                }
            }
            _ => {}
        }
    }
    for (thread, unclosed) in open {
        for b in unclosed {
            events[b].dur = last[&thread] - events[b].ts;
            events[b].ph = "X".into();
        }
    }
}

/// The events of a trace written as `{"traceEvents": [...]}` or as a bare
/// array.
fn event_list(trace: &str) -> Result<Vec<&RawValue>, String> {
    let bad = |e: serde_json::Error| format!("trace is not trace event JSON: {e}");
    if trace.trim_start().starts_with('[') {
        return serde_json::from_str(trace).map_err(bad);
    }
    let top: HashMap<&str, &RawValue> = serde_json::from_str(trace).map_err(bad)?;
    let events = top.get("traceEvents").ok_or("trace without traceEvents")?;
    serde_json::from_str(events.get()).map_err(bad)
}

fn parse(raw: &RawValue) -> Result<Event<'_>, String> {
    let mut v: Value = serde_json::from_str(raw.get()).map_err(|e| format!("trace event: {e}"))?;
    let str_of = |v: &Value, k| v.get(k).and_then(Value::as_str).unwrap_or("").to_owned();
    let name = str_of(&v, "name");
    let args = if READ_ARGS.contains(&name.as_str()) {
        v.get_mut("args").map(Value::take).unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    Ok(Event {
        raw,
        cat: str_of(&v, "cat"),
        ph: str_of(&v, "ph"),
        pid: v.get("pid").and_then(Value::as_i64).unwrap_or(-1),
        tid: v.get("tid").and_then(Value::as_i64).unwrap_or(-1),
        ts: v.get("ts").and_then(Value::as_f64).unwrap_or(0.0),
        dur: v.get("dur").and_then(Value::as_f64).unwrap_or(0.0),
        name,
        args,
    })
}

/// The traced tab's frames and the renderer processes they ran in.
struct TabProcesses {
    start: f64,
    main_frame: Option<String>,
    frames: HashSet<String>,
    pids: HashSet<i64>,
    /// The last process of each frame that had one or committed a document;
    /// `None` when the trace ended before it was ready.
    process: HashMap<String, Option<i64>>,
}

impl TabProcesses {
    fn find(events: &[Event]) -> Result<Self, String> {
        let started = events
            .iter()
            .find(|e| e.name == "TracingStartedInBrowser")
            .ok_or("trace without TracingStartedInBrowser: the tab's processes are unknown")?;
        let mut tab = TabProcesses {
            start: started.ts,
            main_frame: None,
            frames: HashSet::new(),
            pids: HashSet::new(),
            process: HashMap::new(),
        };
        let listed = started
            .args
            .pointer("/data/frames")
            .and_then(Value::as_array);
        for f in listed.into_iter().flatten() {
            let Some(id) = f.get("frame").and_then(Value::as_str) else {
                continue;
            };
            if f.get("parent").is_none() && tab.main_frame.is_none() {
                tab.main_frame = Some(id.to_owned());
            }
            tab.frames.insert(id.to_owned());
            // A crashed page has none.
            if let Some(pid) = f.get("processId").and_then(Value::as_i64) {
                tab.pids.insert(pid);
                tab.process.insert(id.to_owned(), Some(pid));
            }
        }
        // A navigation can move a frame to a new process. When that process
        // is not ready at the commit, the commit has no `processId` and a
        // later `ProcessReadyInBrowser` names the frame and its pid.
        for e in events {
            let data = e.args.get("data");
            let field = |k| data.and_then(|d| d.get(k)).and_then(Value::as_str);
            let ours = |f: Option<&str>| f.is_some_and(|f| tab.frames.contains(f));
            let pid = data
                .and_then(|d| d.get("processId"))
                .and_then(Value::as_i64);
            match e.name.as_str() {
                "FrameCommittedInBrowser" if ours(field("frame")) || ours(field("parent")) => {
                    tab.frames.extend(field("frame").map(str::to_owned));
                }
                "ProcessReadyInBrowser" if ours(field("frame")) => {}
                _ => continue,
            }
            tab.pids.extend(pid);
            tab.process
                .extend(field("frame").map(|f| (f.to_owned(), pid)));
        }
        Ok(tab)
    }

    /// Whether a frame's last process left no event in `kept`. A renderer
    /// records nothing until it has joined the trace, which can be after its
    /// page loaded; all it did by then is lost when the trace ends first
    /// (#707).
    fn lacks_a_process(&self, kept: &[&Event]) -> bool {
        let recorded: HashSet<i64> = kept.iter().filter(|e| e.ph != "M").map(|e| e.pid).collect();
        self.process
            .values()
            .any(|pid| pid.is_none_or(|pid| !recorded.contains(&pid)))
    }

    fn keeps(&self, e: &Event) -> bool {
        if self.pids.contains(&e.pid) {
            return true;
        }
        // Browser-process markers about this tab's frames only; trace viewers
        // need them to find the tab's main thread.
        match e.name.as_str() {
            "TracingStartedInBrowser" => true,
            "FrameCommittedInBrowser" | "ProcessReadyInBrowser" => e
                .args
                .pointer("/data/frame")
                .and_then(Value::as_str)
                .is_some_and(|f| self.frames.contains(f)),
            _ => false,
        }
    }
}

/// Times from the main frame's last navigation in the trace. Only its last
/// process counts: when that one recorded no navigation, the last one here is
/// of the page before.
fn load_timings(events: &[&Event], tab: &TabProcesses) -> LoadTimings {
    let Some(main_frame) = tab.main_frame.as_deref() else {
        return LoadTimings::default();
    };
    let Some(&Some(pid)) = tab.process.get(main_frame) else {
        return LoadTimings::default();
    };
    let in_main = |e: &&&Event| e.pid == pid && e.frame() == Some(main_frame);
    let Some(nav) = events.iter().rev().filter(in_main).find(|e| {
        e.name == "navigationStart"
            && e.args.pointer("/data/isLoadingMainFrame") == Some(&Value::Bool(true))
            && e.data_str("documentLoaderURL").is_some()
    }) else {
        return LoadTimings::default();
    };
    let after = |name: &'static str| {
        events
            .iter()
            .filter(in_main)
            .filter(move |e| e.name == name && e.ts >= nav.ts)
            .map(|e| (e.ts - nav.ts) / 1000.0)
    };
    LoadTimings {
        dom_content_loaded_ms: after("domContentLoadedEventEnd").next(),
        load_ms: after("loadEventEnd").next(),
        first_contentful_paint_ms: after("firstContentfulPaint").next(),
        largest_contentful_paint_ms: after("largestContentfulPaint::Candidate").next_back(),
    }
}

/// One top-level task on a renderer main thread.
struct Task<'e, 'a> {
    task: &'e Event<'a>,
    /// The longest named JavaScript call inside it.
    call: Option<&'e Event<'a>>,
    /// Its longest outermost piece of work, when no named call is found.
    child: Option<&'e Event<'a>>,
}

/// Long tasks and contributors from the renderer main threads.
fn main_thread(events: &[&Event], start: f64) -> TraceSummary {
    let main: HashSet<(i64, i64)> = events
        .iter()
        .filter(|e| e.ph == "M" && e.name == "thread_name")
        .filter(|e| e.args.get("name").and_then(Value::as_str) == Some("CrRendererMain"))
        .map(|e| (e.pid, e.tid))
        .collect();
    let mut slices: Vec<&Event> = events
        .iter()
        .copied()
        .filter(|e| e.ph == "X" && main.contains(&(e.pid, e.tid)))
        .collect();
    // Parents before their children: earlier start, then longer.
    slices.sort_by(|a, b| {
        (a.pid, a.tid)
            .cmp(&(b.pid, b.tid))
            .then(a.ts.total_cmp(&b.ts))
            .then(b.dur.total_cmp(&a.dur))
    });

    let mut tasks: Vec<Task> = Vec::new();
    let mut spent: HashMap<(String, Option<String>), f64> = HashMap::new();
    let mut stack: Vec<&Event> = Vec::new();
    for e in slices {
        while stack
            .last()
            .is_some_and(|top| (top.pid, top.tid) != (e.pid, e.tid) || top.end() <= e.ts)
        {
            stack.pop();
        }
        if stack.is_empty() {
            if e.name == "RunTask" {
                tasks.push(Task {
                    task: e,
                    call: None,
                    child: None,
                });
                stack.push(e);
            }
            continue;
        }
        let task = tasks.last_mut().expect("a task is open while the stack is");
        // The outermost work in the task, under any scheduler wrappers.
        if e.is_work() && !stack.iter().any(|s| s.is_work()) {
            let url = e.data_str("url").map(capped);
            *spent.entry((e.name.clone(), url)).or_default() += e.dur;
            if task.child.is_none_or(|c| e.dur > c.dur) {
                task.child = Some(e);
            }
        }
        if e.name == "FunctionCall"
            && e.data_str("functionName").is_some()
            && task.call.is_none_or(|c| e.dur > c.dur)
        {
            task.call = Some(e);
        }
        stack.push(e);
    }

    let mut long: Vec<&Task> = tasks.iter().filter(|t| t.task.dur > LONG_TASK_US).collect();
    long.sort_by(|a, b| b.task.dur.total_cmp(&a.task.dur));
    let long_tasks = long
        .into_iter()
        .take(MAX_LONG_TASKS)
        .map(|t| {
            // The named call, unless other work took most of the task.
            let call = t
                .call
                .filter(|c| t.child.is_none_or(|w| c.dur * 2.0 >= w.dur));
            let by = call.or(t.child).unwrap_or(t.task);
            LongTask {
                start_ms: (t.task.ts - start) / 1000.0,
                duration_ms: t.task.dur / 1000.0,
                activity: by.name.clone(),
                function: by.data_str("functionName").map(capped),
                url: by.data_str("url").map(capped),
            }
        })
        .collect();

    let mut contributors: Vec<Contributor> = spent
        .into_iter()
        .map(|((activity, url), us)| Contributor {
            activity,
            url,
            total_ms: us / 1000.0,
        })
        .collect();
    contributors.sort_by(|a, b| b.total_ms.total_cmp(&a.total_ms));
    contributors.truncate(MAX_CONTRIBUTORS);

    TraceSummary {
        long_tasks,
        contributors,
        ..TraceSummary::default()
    }
}

/// `s` cut to [`MAX_TEXT`] bytes at a character boundary.
fn capped(s: &str) -> String {
    let mut end = s.len().min(MAX_TEXT);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const TAB: i64 = 10;
    const OTHER: i64 = 20;
    const BROWSER: i64 = 1;

    fn x(pid: i64, name: &str, ts: f64, dur: f64, args: Value) -> Value {
        let cat = if name == "RunTask" {
            "toplevel"
        } else {
            "devtools.timeline"
        };
        json!({ "ph": "X", "cat": cat, "pid": pid, "tid": 1, "name": name, "ts": ts, "dur": dur, "args": args })
    }

    fn trace() -> String {
        let thread = |pid| json!({ "ph": "M", "pid": pid, "tid": 1, "name": "thread_name", "args": { "name": "CrRendererMain" } });
        let mark = |name: &str, ts: f64| json!({ "ph": "R", "pid": TAB, "tid": 1, "name": name, "ts": ts, "args": { "frame": "F1", "data": { "isLoadingMainFrame": true, "documentLoaderURL": "http://a/page" } } });
        json!({ "traceEvents": [
            { "ph": "I", "pid": BROWSER, "tid": 1, "name": "TracingStartedInBrowser", "ts": 1000.0,
              "args": { "data": { "frames": [ { "frame": "F1", "processId": TAB, "url": "http://a/" } ] } } },
            thread(TAB),
            thread(OTHER),
            mark("navigationStart", 2000.0),
            mark("domContentLoadedEventEnd", 12000.0),
            mark("loadEventEnd", 22000.0),
            // A short task: one script evaluation.
            x(TAB, "RunTask", 30000.0, 10000.0, json!({})),
            x(TAB, "EvaluateScript", 30000.0, 9000.0, json!({ "data": { "url": "http://a/app.js" } })),
            // A long task: an event dispatch whose handler is the named call,
            // under a scheduler wrapper that is not work.
            x(TAB, "RunTask", 100000.0, 200000.0, json!({})),
            json!({ "ph": "X", "cat": "toplevel", "pid": TAB, "tid": 1, "name": "ThreadControllerImpl::RunTask", "ts": 100000.0, "dur": 199500.0 }),
            x(TAB, "EventDispatch", 100000.0, 199000.0, json!({})),
            x(TAB, "FunctionCall", 100500.0, 198000.0, json!({ "data": { "functionName": "spin", "url": "http://a/app.js" } })),
            // Another context's renderer and a browser-process event: never kept.
            x(OTHER, "RunTask", 100000.0, 900000.0, json!({})),
            x(BROWSER, "NavigationRequest", 5000.0, 10.0, json!({ "data": { "url": "http://secret/" } })),
        ] })
        .to_string()
    }

    #[test]
    fn a_long_task_is_named_by_its_longest_call() {
        let (_, s) = process(&trace()).unwrap();
        assert_eq!(s.long_tasks.len(), 1, "{:?}", s.long_tasks);
        let t = &s.long_tasks[0];
        assert_eq!(t.activity, "FunctionCall");
        assert_eq!(t.function.as_deref(), Some("spin"));
        assert_eq!(t.url.as_deref(), Some("http://a/app.js"));
        assert_eq!((t.start_ms, t.duration_ms), (99.0, 200.0));
        assert_eq!(s.duration_ms, 299.0);
    }

    #[test]
    fn load_timings_count_from_the_main_frame_navigation() {
        let (_, s) = process(&trace()).unwrap();
        assert_eq!(s.load.dom_content_loaded_ms, Some(10.0));
        assert_eq!(s.load.load_ms, Some(20.0));
        assert_eq!(s.load.first_contentful_paint_ms, None);
    }

    #[test]
    fn contributors_are_the_outermost_work_in_tasks_largest_first() {
        let (_, s) = process(&trace()).unwrap();
        let got: Vec<_> = s
            .contributors
            .iter()
            .map(|c| (c.activity.as_str(), c.url.as_deref(), c.total_ms))
            .collect();
        // The FunctionCall inside EventDispatch is not counted twice.
        assert_eq!(
            got,
            [
                ("EventDispatch", None, 199.0),
                ("EvaluateScript", Some("http://a/app.js"), 9.0)
            ]
        );
    }

    #[test]
    fn the_file_keeps_only_the_tabs_processes() {
        let (out, _) = process(&trace()).unwrap();
        let v: Value = serde_json::from_str(&out).unwrap();
        let events = v["traceEvents"].as_array().unwrap();
        assert!(
            events
                .iter()
                .all(|e| e["pid"] == TAB || e["name"] == "TracingStartedInBrowser")
        );
        assert!(!out.contains("secret"), "{out}");
        assert_eq!(events.len(), 11);
    }

    #[test]
    fn a_frame_moved_to_a_new_process_is_followed() {
        let t = json!([
            { "ph": "I", "pid": BROWSER, "tid": 1, "name": "TracingStartedInBrowser", "ts": 0.0,
              "args": { "data": { "frames": [ { "frame": "F1", "processId": TAB } ] } } },
            // The shape Chromium 157 records for a cross-site navigation
            // whose renderer starts after the commit.
            { "ph": "I", "pid": BROWSER, "tid": 1, "name": "FrameCommittedInBrowser", "ts": 1.0,
              "args": { "data": { "frame": "F1", "url": "http://b/" } } },
            { "ph": "I", "pid": BROWSER, "tid": 1, "name": "ProcessReadyInBrowser", "ts": 2.0,
              "args": { "data": { "frame": "F1", "processId": 30 } } },
            { "ph": "I", "pid": BROWSER, "tid": 1, "name": "ProcessReadyInBrowser", "ts": 2.0,
              "args": { "data": { "frame": "OTHER", "processId": OTHER } } },
            x(30, "RunTask", 3.0, 1.0, json!({})),
            x(OTHER, "RunTask", 3.0, 1.0, json!({})),
        ])
        .to_string();
        let (out, _) = process(&t).unwrap();
        let v: Value = serde_json::from_str(&out).unwrap();
        let pids: Vec<_> = v["traceEvents"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["pid"].as_i64().unwrap())
            .collect();
        assert_eq!(pids, [BROWSER, BROWSER, BROWSER, 30]);
    }

    /// A trace of one renderer (`TAB`, tid 1) holding `slices` after the
    /// start marker.
    fn tab_trace(slices: Vec<Value>) -> String {
        let mut events = vec![
            json!({ "ph": "I", "pid": BROWSER, "tid": 1, "name": "TracingStartedInBrowser", "ts": 0.0,
                    "args": { "data": { "frames": [ { "frame": "F1", "processId": TAB } ] } } }),
            json!({ "ph": "M", "pid": TAB, "tid": 1, "name": "thread_name", "args": { "name": "CrRendererMain" } }),
            json!({ "ph": "M", "pid": TAB, "tid": 2, "name": "thread_name", "args": { "name": "Compositor" } }),
        ];
        events.extend(slices);
        Value::Array(events).to_string()
    }

    /// A task as Chromium writes it in two halves.
    fn half(ph: &str, ts: f64) -> Value {
        json!({ "ph": ph, "cat": "toplevel", "pid": TAB, "tid": 1, "name": "RunTask", "ts": ts })
    }

    #[test]
    fn begin_and_end_events_make_a_task() {
        let (_, s) = process(&tab_trace(vec![
            half("B", 0.0),
            x(TAB, "EventDispatch", 1000.0, 50000.0, json!({})),
            half("E", 80000.0),
        ]))
        .unwrap();
        assert_eq!(s.long_tasks.len(), 1, "{:?}", s.long_tasks);
        assert_eq!(s.long_tasks[0].duration_ms, 80.0);
    }

    // Seen on real Chromium: the trace stopped right after a click, while the
    // click's task was still running, and the task's long call was missing.
    #[test]
    fn a_task_still_open_when_the_trace_stops_counts_to_its_last_event() {
        let (_, s) = process(&tab_trace(vec![
            x(TAB, "RunTask", 0.0, 1000.0, json!({})),
            half("B", 5000.0),
            x(TAB, "EventDispatch", 10000.0, 200000.0, json!({})),
            x(
                TAB,
                "FunctionCall",
                10100.0,
                199000.0,
                json!({ "data": { "functionName": "spin" } }),
            ),
            x(TAB, "PrePaint", 210000.0, 500.0, json!({})),
        ]))
        .unwrap();
        assert_eq!(s.long_tasks.len(), 1, "{:?}", s.long_tasks);
        let t = &s.long_tasks[0];
        assert_eq!(t.function.as_deref(), Some("spin"));
        assert_eq!(t.duration_ms, 205.5);
    }

    #[test]
    fn work_that_dwarfs_the_named_call_names_the_task() {
        let (_, s) = process(&tab_trace(vec![
            x(TAB, "RunTask", 0.0, 200000.0, json!({})),
            x(TAB, "EventDispatch", 0.0, 10000.0, json!({})),
            x(
                TAB,
                "FunctionCall",
                0.0,
                5000.0,
                json!({ "data": { "functionName": "onclick" } }),
            ),
            x(TAB, "Layout", 10000.0, 150000.0, json!({})),
        ]))
        .unwrap();
        assert_eq!(s.long_tasks[0].activity, "Layout");
        assert_eq!(s.long_tasks[0].function, None);
    }

    #[test]
    fn long_tasks_are_over_50ms_longest_first_and_capped() {
        let mut slices: Vec<Value> = (0..12)
            .map(|i| {
                x(
                    TAB,
                    "RunTask",
                    i as f64 * 1e6,
                    60000.0 + i as f64 * 1000.0,
                    json!({}),
                )
            })
            .collect();
        slices.push(x(TAB, "RunTask", 20e6, 50000.0, json!({})));
        // Work on another thread of the renderer is not main-thread work.
        slices.push(json!({ "ph": "X", "cat": "toplevel", "pid": TAB, "tid": 2, "name": "RunTask", "ts": 30e6, "dur": 900000.0 }));
        let (_, s) = process(&tab_trace(slices)).unwrap();
        let exactly_50 = process(&tab_trace(vec![x(TAB, "RunTask", 0.0, 50000.0, json!({}))]));
        assert!(exactly_50.unwrap().1.long_tasks.is_empty());
        let durations: Vec<_> = s.long_tasks.iter().map(|t| t.duration_ms).collect();
        assert_eq!(
            durations,
            [71.0, 70.0, 69.0, 68.0, 67.0, 66.0, 65.0, 64.0, 63.0, 62.0]
        );
    }

    #[test]
    fn contributors_are_capped_and_page_strings_cut() {
        let long_url = format!("http://a/{}", "é".repeat(MAX_TEXT));
        let mut slices = vec![x(TAB, "RunTask", 0.0, 1e6, json!({}))];
        for (i, name) in ["A", "B", "C", "D", "E", "F"].iter().enumerate() {
            slices.push(x(TAB, name, i as f64 * 1000.0, 900.0 - i as f64, json!({})));
        }
        slices.push(x(
            TAB,
            "EvaluateScript",
            10000.0,
            100.0,
            json!({ "data": { "url": long_url } }),
        ));
        let (_, s) = process(&tab_trace(slices)).unwrap();
        let names: Vec<_> = s.contributors.iter().map(|c| c.activity.as_str()).collect();
        assert_eq!(names, ["A", "B", "C", "D", "E"]);
        let (_, s) = process(&tab_trace(vec![
            x(TAB, "RunTask", 0.0, 60000.0, json!({})),
            x(
                TAB,
                "EvaluateScript",
                0.0,
                60000.0,
                json!({ "data": { "url": long_url } }),
            ),
        ]))
        .unwrap();
        let url = s.long_tasks[0].url.as_deref().unwrap();
        assert!(
            url.len() <= MAX_TEXT && long_url.starts_with(url),
            "{}",
            url.len()
        );
    }

    #[test]
    fn load_timings_follow_the_last_navigation() {
        let mark = |name: &str, ts: f64| json!({ "ph": "R", "pid": TAB, "tid": 1, "name": name, "ts": ts, "args": { "frame": "F1", "data": { "isLoadingMainFrame": true, "documentLoaderURL": "http://a/" } } });
        let (_, s) = process(&tab_trace(vec![
            mark("navigationStart", 1000.0),
            mark("loadEventEnd", 5000.0),
            mark("navigationStart", 10000.0),
            mark("largestContentfulPaint::Candidate", 12000.0),
            mark("loadEventEnd", 13000.0),
            mark("largestContentfulPaint::Candidate", 14000.0),
        ]))
        .unwrap();
        assert_eq!(s.load.load_ms, Some(3.0));
        assert_eq!(s.load.largest_contentful_paint_ms, Some(4.0));
    }

    /// A page in `TAB` with a load of its own, then a commit to another site.
    fn left_for_another_site(after: Vec<Value>) -> String {
        let mark = |name: &str, ts: f64| json!({ "ph": "R", "pid": TAB, "tid": 1, "name": name, "ts": ts, "args": { "frame": "F1", "data": { "isLoadingMainFrame": true, "documentLoaderURL": "http://a/" } } });
        let mut events = vec![
            mark("navigationStart", 1000.0),
            mark("loadEventEnd", 5000.0),
        ];
        events.extend(after);
        tab_trace(events)
    }

    fn browser(name: &str, ts: f64, data: Value) -> Value {
        json!({ "ph": "I", "pid": BROWSER, "tid": 1, "name": name, "ts": ts, "args": { "data": data } })
    }

    // Seen on real Chromium (#707): the trace ended before the new renderer
    // had joined it, so not one of its events was there.
    #[test]
    fn a_page_process_without_events_makes_the_trace_incomplete() {
        let commit = |data| browser("FrameCommittedInBrowser", 6000.0, data);
        let ready = |data| browser("ProcessReadyInBrowser", 7000.0, data);
        for after in [
            vec![commit(json!({ "frame": "F1", "processId": 30 }))],
            vec![
                commit(json!({ "frame": "F1" })),
                ready(json!({ "frame": "F1", "processId": 30 })),
            ],
            // The process was not even ready.
            vec![commit(json!({ "frame": "F1" }))],
        ] {
            let (_, s) = process(&left_for_another_site(after)).unwrap();
            assert!(s.incomplete);
            // Not the load of the page before.
            assert_eq!(s.load, LoadTimings::default());
        }
    }

    #[test]
    fn a_missing_frame_process_leaves_the_pages_own_load() {
        let (_, s) = process(&left_for_another_site(vec![browser(
            "FrameCommittedInBrowser",
            6000.0,
            json!({ "frame": "F2", "parent": "F1", "processId": 30 }),
        )]))
        .unwrap();
        assert!(s.incomplete);
        assert_eq!(s.load.load_ms, Some(4.0));
    }

    #[test]
    fn a_trace_with_events_of_every_page_process_is_complete() {
        for (load_ms, after) in [
            (Some(4.0), vec![]),
            // It joined after its load: the load here is the page before's.
            (
                None,
                vec![
                    browser("FrameCommittedInBrowser", 6000.0, json!({ "frame": "F1" })),
                    browser(
                        "ProcessReadyInBrowser",
                        7000.0,
                        json!({ "frame": "F1", "processId": 30 }),
                    ),
                    x(30, "RunTask", 8000.0, 1.0, json!({})),
                ],
            ),
            // Another tab's frame.
            (
                Some(4.0),
                vec![browser(
                    "FrameCommittedInBrowser",
                    6000.0,
                    json!({ "frame": "OTHER", "processId": OTHER }),
                )],
            ),
        ] {
            let (_, s) = process(&left_for_another_site(after)).unwrap();
            assert!(!s.incomplete);
            assert_eq!(s.load.load_ms, load_ms);
        }
        // A tab that crashed before the trace has no process.
        let crashed = json!([browser(
            "TracingStartedInBrowser",
            0.0,
            json!({ "frames": [{ "frame": "F1" }] })
        )]);
        assert!(!process(&crashed.to_string()).unwrap().1.incomplete);
    }

    #[test]
    fn a_trace_without_its_start_marker_is_refused() {
        let err = process(r#"{"traceEvents":[]}"#).unwrap_err();
        assert!(err.contains("TracingStartedInBrowser"), "{err}");
    }
}
