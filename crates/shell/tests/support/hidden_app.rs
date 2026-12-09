//! The windowless app a daemon starts for a WebKit workspace, as the shell's
//! tests find and end it.
#![allow(dead_code, reason = "each test binary uses part of this")]

/// Ends the engine host this test's daemon started, if any, by the process
/// id behind its instance socket in the test's own state directory: it runs
/// in its own process group and outlives the daemon. Other sessions' apps
/// are never touched. Looked up at drop, so a failed start is cleaned too.
pub struct EngineHost(std::path::PathBuf);

impl EngineHost {
    /// For the app that listens on `instance`. A test that is stopped for
    /// keeping the desktop too long never drops this: the limit then ends
    /// the app, by the same socket.
    pub fn new(instance: std::path::PathBuf) -> Self {
        crate::window_lock::owns(&instance);
        Self(instance)
    }
}

impl Drop for EngineHost {
    fn drop(&mut self) {
        let instance = self.0.clone();
        // Off this test's runtime, which may be the one dropping this.
        let pid = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_io()
                .build()
                .ok()?;
            runtime.block_on(async {
                let stream = tokio::net::UnixStream::connect(&instance).await.ok()?;
                stream.peer_cred().ok()?.pid()
            })
        })
        .join()
        .ok()
        .flatten();
        if let Some(pid) = pid {
            let _ = std::process::Command::new("kill")
                .arg(pid.to_string())
                .status();
        }
    }
}

/// The app's persistent WebKit stores, by directory name.
pub fn stores() -> std::collections::BTreeSet<String> {
    let dir = std::env::home_dir()
        .unwrap()
        .join("Library/WebKit/clast-browser-shell/WebsiteDataStore");
    std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .filter_map(|e| e.ok()?.file_name().into_string().ok())
                .collect()
        })
        .unwrap_or_default()
}
