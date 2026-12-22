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
