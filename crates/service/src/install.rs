//! Installs the browser in the background (#924). The first call that needs
//! it starts the install. Until the install reports progress it is only
//! checking the cache, and every call waits for it (#944). Once a download
//! has started, the first call waits a moment more and then every call
//! answers [`EngineError::Installing`] with its progress at once. A failed install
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

/// Installs the browser, blocking; runs on a blocking thread. It reports
/// progress, `(0, None)` included, only once it downloads.
type Fetch<T> = dyn Fn(Progress) -> io::Result<T> + Send + Sync;

/// How long the call that starts an install waits for its download.
const GRACE: Duration = Duration::from_millis(500);

enum Status<T> {
    Idle,
    /// Started, with no progress reported: looking in the cache.
    Checking,
    Running {
        done: u64,
        total: Option<u64>,
    },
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
                *s = Status::Checking;
            }
            idle
        });
        if start {
            self.spawn();
        }
        // The sender lives as long as `self`, so this cannot fail.
        let _ = changes.wait_for(|s| !matches!(s, Status::Checking)).await;
        if start {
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
            // Another call reported the failure just now; `Checking` was
            // waited out above.
            Status::Idle | Status::Checking => false,
        });
        out
    }

    fn spawn(&self) {
        let (status, fetch) = (self.status.clone(), self.fetch.clone());
        tokio::task::spawn_blocking(move || {
            let report = |done, total| {
                status.send_modify(|s| {
                    if let Status::Checking | Status::Running { .. } = s {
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

    #[tokio::test(flavor = "multi_thread")]
    async fn a_slow_cache_check_is_waited_for_by_every_call() {
        // A cached build: no progress, and slower than the grace.
        let installer = Arc::new(
            Installer::new(|_| {
                std::thread::sleep(Duration::from_millis(300));
                Ok(7)
            })
            .with_grace(Duration::from_millis(20)),
        );
        let (a, b) = tokio::join!(installer.get(), installer.get());
        assert_eq!((*a.unwrap(), *b.unwrap()), (7, 7));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_download_answers_installing_after_the_grace() {
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let wait = std::sync::Mutex::new(wait);
        let installer = Installer::new(move |progress| {
            progress(0, None);
            progress(42_500_000, Some(129_100_000));
            wait.lock().unwrap().recv().ok();
            Ok(7)
        })
        .with_grace(Duration::from_millis(20));
        for _ in 0..2 {
            match installer.get().await {
                Err(EngineError::Installing(msg)) => assert!(msg.contains("42 of 130 MB"), "{msg}"),
                other => panic!("{:?}", other.map(|v| *v)),
            }
        }
        release.send(()).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while installer.get().await.is_err() {
            assert!(std::time::Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
}
