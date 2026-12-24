//! Performance traces and video recordings of a tab (feature `recording`).

use crate::{Client, Op, Recording, Reply, Result, Tab, TraceSummary, unexpected};

impl Client {
    /// Traces and recordings of this connection's tabs.
    pub fn recording(&mut self) -> Recorder<'_> {
        Recorder(self)
    }
}

/// Traces and records tabs; from [`Client::recording`]. Each call uses the
/// handle up: `client.recording().chromium_trace_start(..)`.
pub struct Recorder<'a>(&'a mut Client);

impl Recorder<'_> {
    /// Starts a performance trace of the tab (`chromium.*`: Chromium only;
    /// other engines answer [`ErrorCode::Unsupported`](crate::ErrorCode::Unsupported)).
    pub async fn chromium_trace_start(self, tab: &Tab) -> Result<()> {
        self.0
            .done(Op::ChromiumTraceStart { tab: tab.0.clone() })
            .await
    }

    /// Stops the tab's trace: load timings, long tasks and the largest
    /// contributors, plus the path of the raw trace on the service's machine.
    pub async fn chromium_trace_stop(self, tab: &Tab) -> Result<TraceSummary> {
        match self
            .0
            .request(Op::ChromiumTraceStop { tab: tab.0.clone() })
            .await?
        {
            Reply::Trace(summary) => Ok(summary),
            other => Err(unexpected(other)),
        }
    }

    /// Starts recording the tab as a video (`chromium.*`: Chromium only;
    /// other engines answer [`ErrorCode::Unsupported`](crate::ErrorCode::Unsupported)).
    /// A tab records once at a time; closing it discards the recording.
    pub async fn chromium_record_start(self, tab: &Tab) -> Result<()> {
        self.0
            .done(Op::ChromiumRecordStart { tab: tab.0.clone() })
            .await
    }

    /// Stops the tab's recording: its duration, frame count and the path of
    /// the `.mov` file on the service's machine.
    pub async fn chromium_record_stop(self, tab: &Tab) -> Result<Recording> {
        match self
            .0
            .request(Op::ChromiumRecordStop { tab: tab.0.clone() })
            .await?
        {
            Reply::Recording(recording) => Ok(recording),
            other => Err(unexpected(other)),
        }
    }
}

/// Load timings, long tasks and contributors. Page text stays between untrusted markers.
pub fn describe_trace(t: &TraceSummary) -> String {
    let ms = |v: f64| format!("{v:.0} ms");
    let mut out = vec![format!("trace of {}", ms(t.duration_ms))];
    if t.incomplete {
        out.push(
            "incomplete: the trace ended before a page process that started during it had \
             joined, so the events of that page or frame are missing; trace again and stop a \
             little later"
                .into(),
        );
    }
    let url = |url: &str| {
        let url = crate::Untrusted {
            origin: "trace".into(),
            nonce: crate::new_action_id(),
            text: url.to_owned(),
        };
        format!("\nscript URL:\n{}", url.marked())
    };
    let load = [
        ("DOMContentLoaded", t.load.dom_content_loaded_ms),
        ("load", t.load.load_ms),
        ("first contentful paint", t.load.first_contentful_paint_ms),
        (
            "largest contentful paint",
            t.load.largest_contentful_paint_ms,
        ),
    ];
    for (what, at) in load {
        if let Some(at) = at {
            out.push(format!("{what} at {}", ms(at)));
        }
    }
    if t.long_tasks.is_empty() {
        out.push("no long tasks".into());
    }
    for task in &t.long_tasks {
        let script = task.url.as_deref().map(url).unwrap_or_default();
        out.push(format!(
            "long task {} at {}: {}{script}",
            ms(task.duration_ms),
            ms(task.start_ms),
            task.activity
        ));
        if let Some(function) = &task.function {
            out.push(format!("function:\n{}", function.marked()));
        }
    }
    if !t.contributors.is_empty() {
        out.push("main-thread time, largest first:".into());
    }
    for c in &t.contributors {
        let script = c.url.as_deref().map(url).unwrap_or_default();
        out.push(format!("{}: {}{script}", c.activity, ms(c.total_ms)));
    }
    if let Some(took) = t.slow_end_ms {
        out.push(format!(
            "the browser took {} to end the trace, likely its 5 s wait for a page process that \
             started during the trace and did not confirm the end; a very large trace can take \
             as long",
            ms(took)
        ));
    }
    out.push(format!("raw trace: {}", one_line(&t.file)));
    out.join("\n")
}

/// The movie's duration, frame count and path.
pub fn describe_recording(rec: &Recording) -> String {
    let cut = if rec.truncated {
        "\nthe video reached its size limit and ends early"
    } else {
        ""
    };
    format!(
        "recorded {} ms, {} frames\nfile: {}{cut}",
        rec.duration_ms,
        rec.frames,
        one_line(&rec.file)
    )
}

fn one_line(path: &str) -> String {
    let mut out = String::new();
    for c in path.chars() {
        if c.is_control() {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_trace_without_a_pages_events_says_so() {
        let reply = serde_json::json!({
            "duration_ms": 200.0, "load": {}, "long_tasks": [], "contributors": [],
            "incomplete": true, "file": "/traces/1.json",
        });
        let trace: TraceSummary = serde_json::from_value(reply.clone()).unwrap();
        assert_eq!(serde_json::to_value(&trace).unwrap(), reply);
        let text = describe_trace(&trace);
        assert!(
            text.contains("events of that page or frame are missing"),
            "{text}"
        );
    }

    #[test]
    fn a_trace_that_ended_slowly_says_why() {
        let reply = serde_json::json!({
            "duration_ms": 200.0, "load": {}, "long_tasks": [], "contributors": [],
            "file": "/traces/1.json",
        });
        // As from a service that does not know the field.
        let mut trace: TraceSummary = serde_json::from_value(reply.clone()).unwrap();
        assert_eq!(serde_json::to_value(&trace).unwrap(), reply);
        assert!(!describe_trace(&trace).contains("to end the trace"));
        assert!(!describe_trace(&trace).contains("incomplete"));
        trace.slow_end_ms = Some(5090.0);
        let text = describe_trace(&trace);
        assert!(text.contains("took 5090 ms to end the trace"), "{text}");
    }
}
