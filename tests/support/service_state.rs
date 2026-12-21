/// A temporary state directory for a service that a client starts. On macOS
/// the client starts it as a launchd job, which stays loaded after the
/// service exits, so dropping this unloads the job.
pub struct StateDir(tempfile::TempDir);

impl StateDir {
    /// In `/tmp`: Unix socket paths are short, and TMPDIR can be long.
    pub fn new(prefix: &str) -> Self {
        let root = if cfg!(windows) {
            std::env::temp_dir()
        } else {
            "/tmp".into()
        };
        Self(
            tempfile::Builder::new()
                .prefix(prefix)
                .tempdir_in(root)
                .unwrap(),
        )
    }

    pub fn path(&self) -> &std::path::Path {
        self.0.path()
    }
}

#[cfg(unix)]
impl Drop for StateDir {
    fn drop(&mut self) {
        let plist = self.path().join("launchd.plist");
        if !plist.exists() {
            return;
        }
        let uid = std::os::unix::fs::MetadataExt::uid(&plist.metadata().unwrap());
        let _ = std::process::Command::new("launchctl")
            .args(["bootout", &format!("gui/{uid}")])
            .arg(&plist)
            .output();
    }
}
