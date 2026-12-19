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

/// The persistent WebKit stores on disk that the service in `state_dir`
/// named for its spaces and workspaces, by directory name. Every
/// `clast-browser-shell` on this Mac keeps its stores in the same directory,
/// so a test never looks at the others.
pub fn stores(state_dir: &std::path::Path) -> Vec<String> {
    let Ok(file) = std::fs::read(state_dir.join("spaces.json")) else {
        return Vec::new();
    };
    let kept: serde_json::Value = serde_json::from_slice(&file).unwrap();
    let list = |key: &str| kept[key].as_array().cloned().unwrap_or_default();
    let named = list("spaces").into_iter().chain(list("deleted"));
    let stores = named.map(|entry| entry["store"].clone());
    stores
        .chain(list("workspaces"))
        .map(|id| directory_name(id.as_str().unwrap()))
        .filter(|name| store_exists(name))
        .collect()
}

/// The directory WebKit names after the store `id`, 32 hex digits.
fn directory_name(id: &str) -> String {
    [0..8, 8..12, 12..16, 16..20, 20..32]
        .map(|part| &id[part])
        .join("-")
}

/// Whether the store with this directory name is on disk.
pub fn store_exists(name: &str) -> bool {
    std::env::home_dir()
        .unwrap()
        .join("Library/WebKit/clast-browser-shell/WebsiteDataStore")
        .join(name)
        .exists()
}
