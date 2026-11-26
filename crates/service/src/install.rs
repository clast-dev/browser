//! Installs the browser in the background (#924). The first call that needs
//! it starts the install and waits a moment, long enough for one that only
//! finds the browser in its cache; while a download runs, every call answers
//! [`EngineError::Installing`] with its progress at once. A failed install
//! answers [`EngineError::InstallFailed`] once, and the next call starts it
//! again.

use std::io;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;

use clast_browser_engine::{EngineError, Result};
use tokio::sync::watch;

/// Called with the bytes downloaded so far and the total, when known.
pub type Progress<'a> = &'a dyn Fn(u64, Option<u64>);

/// Installs the browser, blocking; runs on a blocking thread.
type Fetch<T> = dyn Fn(Progress) -> io::Result<T> + Send + Sync;

/// How long the call that starts an install waits for it.
const GRACE: Duration = Duration::from_millis(500);

enum Status<T> {
    Idle,
    Running { done: u64, total: Option<u64> },
    Ready(Arc<T>),
    Failed(String),
}

pub struct Installer<T> {
    status: Arc<watch::Sender<Status<T>>>,
    fetch: Arc<Fetch<T>>,
    grace: Duration,
}

impl<T: Send + Sync + 'static> Installer<T> {
    /// An installer that runs `fetch` on first use, and again after it failed.
    pub fn new(fetch: impl Fn(Progress) -> io::Result<T> + Send + Sync + 'static) -> Self {
        Self {
            status: Arc::new(watch::Sender::new(Status::Idle)),
            fetch: Arc::new(fetch),
            grace: GRACE,
        }
    }

    /// An installer for a browser that is already installed.
    pub fn ready(value: T) -> Self {
        let installer = Self::new(|_| Err(io::Error::other("already installed")));
        installer
            .status
            .send_replace(Status::Ready(Arc::new(value)));
        installer
    }

    /// How long the call that starts an install waits for it (500 ms unless
    /// set).
    #[must_use]
    pub fn with_grace(mut self, grace: Duration) -> Self {
        self.grace = grace;
        self
    }

    /// The installed browser, or why it is not there yet. Starts the
    /// install when none ran or the last one failed and was reported.
    pub async fn get(&self) -> Result<Arc<T>> {
        let mut changes = self.status.subscribe();
        let start = self.status.send_if_modified(|s| {
            let idle = matches!(s, Status::Idle);
            if idle {
                *s = Status::Running {
                    done: 0,
                    total: None,
                };
            }
            idle
        });
        if start {
            self.spawn();
            let finished = changes.wait_for(|s| !matches!(s, Status::Running { .. }));
            let _ = tokio::time::timeout(self.grace, finished).await;
        }
        let mut out = Err(EngineError::InstallFailed(
            "the download failed; the next call tries again".into(),
        ));
        self.status.send_if_modified(|s| match s {
            Status::Ready(value) => {
                out = Ok(value.clone());
                false
            }
            Status::Running { done, total } => {
                out = Err(EngineError::Installing(describe(*done, *total)));
                false
            }
            // Reported once: the next call starts the install again.
            Status::Failed(reason) => {
                out = Err(EngineError::InstallFailed(std::mem::take(reason)));
                *s = Status::Idle;
                true
            }
            // Another call reported the failure just now.
            Status::Idle => false,
        });
        out
    }

    fn spawn(&self) {
        let (status, fetch) = (self.status.clone(), self.fetch.clone());
        tokio::task::spawn_blocking(move || {
            let report = |done, total| {
                status.send_modify(|s| {
                    if let Status::Running { .. } = s {
                        *s = Status::Running { done, total };
                    }
                });
            };
            let outcome = std::panic::catch_unwind(AssertUnwindSafe(|| fetch(&report)));
            status.send_replace(match outcome {
                Ok(Ok(value)) => Status::Ready(Arc::new(value)),
                Ok(Err(e)) => Status::Failed(e.to_string()),
                Err(_) => Status::Failed("the installer panicked".into()),
            });
        });
    }
}

fn describe(done: u64, total: Option<u64>) -> String {
    const MB: u64 = 1_000_000;
    let so_far = match total {
        _ if done == 0 => String::new(),
        Some(total) => format!(": {} of {} MB", done / MB, total.div_ceil(MB)),
        None => format!(": {} MB so far", done / MB),
    };
    format!("downloading the browser{so_far}; try again in a few seconds")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_reads_in_megabytes() {
        assert_eq!(
            describe(0, Some(130_000_000)),
            "downloading the browser; try again in a few seconds"
        );
        assert_eq!(
            describe(42_500_000, Some(129_100_000)),
            "downloading the browser: 42 of 130 MB; try again in a few seconds"
        );
        assert_eq!(
            describe(7_000_000, None),
            "downloading the browser: 7 MB so far; try again in a few seconds"
        );
    }

    #[tokio::test]
    async fn a_quick_install_answers_within_the_grace() {
        let installer = Installer::new(|_| Ok(7));
        assert_eq!(*installer.get().await.unwrap(), 7);
    }
}
