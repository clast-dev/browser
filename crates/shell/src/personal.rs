//! The shell's personal Chromium process and persistent profile.

use std::collections::HashSet;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use clast_browser_engine::{Context, Engine, TabId};
use clast_browser_engine_chromium::{
    Chromium, ChromiumContext, HeldChrome, LaunchOptions, default_cache_dir, hold_chrome,
};

/// Owns the shell's only personal browser. Its context never enters the
/// workspace service, so there is no session, token, or agent endpoint.
pub struct Personal {
    profile: PathBuf,
    running: Option<Running>,
}

struct Running {
    engine: Chromium,
    context: Arc<ChromiumContext>,
    tabs: HashSet<TabId>,
    _held: HeldChrome,
}

impl Personal {
    pub fn new(state_dir: PathBuf) -> Self {
        Self {
            profile: state_dir.join("personal-chromium"),
            running: None,
        }
    }

    pub fn context(&self) -> Option<&Arc<ChromiumContext>> {
        let running = self.running.as_ref()?;
        (!running.engine.exited() && !running.tabs.is_empty()).then_some(&running.context)
    }

    pub fn exited(&self) -> bool {
        self.running
            .as_ref()
            .is_some_and(|running| running.engine.exited())
    }

    pub async fn open(&mut self) -> Result<TabId, String> {
        if self
            .running
            .as_ref()
            .is_some_and(|running| running.engine.exited() || running.tabs.is_empty())
        {
            self.shutdown().await;
        }
        if let Some(running) = &mut self.running {
            return running.open().await;
        }

        let mut running = Running::launch(&self.profile).await?;
        match running.open().await {
            Ok(tab) => {
                self.running = Some(running);
                Ok(tab)
            }
            Err(error) => {
                running.engine.close().await;
                Err(error)
            }
        }
    }

    pub async fn close(&mut self, tab: &TabId) -> Result<(), String> {
        let Some(running) = &mut self.running else {
            return Ok(());
        };
        if !running.engine.exited() && running.tabs.contains(tab) {
            let closed = running.context.close_tab(tab).await;
            if !running.engine.exited() {
                closed.map_err(|error| error.to_string())?;
            }
            running.tabs.remove(tab);
        }
        if running.tabs.is_empty() || running.engine.exited() {
            self.shutdown().await;
        }
        Ok(())
    }

    pub async fn shutdown(&mut self) {
        if let Some(running) = &mut self.running {
            // Keep the process until it is reaped, even if this call is
            // cancelled. The next open will finish closing it first.
            running.tabs.clear();
            running.engine.close().await;
            self.running = None;
        }
    }
}

impl Running {
    async fn launch(profile: &Path) -> Result<Self, String> {
        let held = tokio::task::spawn_blocking(|| hold_chrome(&default_cache_dir()))
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| format!("Could not prepare Chromium: {error}"))?;
        std::fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(profile)
            .map_err(|error| format!("Could not create the personal Chromium profile: {error}"))?;
        let engine = Chromium::launch(
            &held.exe,
            &LaunchOptions {
                profile: Some(profile.to_owned()),
                ..LaunchOptions::default()
            },
        )
        .await
        .map_err(|error| error.to_string())?;
        let context = match engine.create_context().await {
            Ok(context) => Arc::new(context),
            Err(error) => {
                engine.close().await;
                return Err(error.to_string());
            }
        };
        Ok(Self {
            engine,
            context,
            tabs: HashSet::new(),
            _held: held,
        })
    }

    async fn open(&mut self) -> Result<TabId, String> {
        let tab = self
            .context
            .open_tab(None)
            .await
            .map_err(|error| error.to_string())?;
        self.tabs.insert(tab.clone());
        Ok(tab)
    }
}

// The native shell runs on macOS. Linux CI may lack Chromium's sandbox.
#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    use std::process::Command;
    use std::time::Duration;

    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn uses_one_browser_until_the_last_tab_closes() {
        let state = tempfile::tempdir().unwrap();
        let mut personal = Personal::new(state.path().join("shell"));
        assert!(personal.context().is_none());
        assert!(!state.path().join("shell").exists());
        let first = personal.open().await.unwrap();
        let context = Arc::clone(personal.context().unwrap());
        let second = personal.open().await.unwrap();
        assert_ne!(first, second);
        assert!(Arc::ptr_eq(&context, personal.context().unwrap()));
        assert_eq!(context.list_tabs().await.unwrap().len(), 2);

        personal.close(&first).await.unwrap();
        assert!(Arc::ptr_eq(&context, personal.context().unwrap()));
        let remaining = context.list_tabs().await.unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].0, second);
        personal.close(&second).await.unwrap();
        assert!(personal.context().is_none());
        assert!(context.list_tabs().await.is_err());
    }

    #[tokio::test]
    async fn site_storage_survives_restarting_the_shell_and_stays_in_its_profile() {
        let state = tempfile::tempdir().unwrap();
        let origin = storage_fixture().await;
        let mut personal = Personal::new(state.path().join("shell"));
        let tab = personal.open().await.unwrap();
        let context = personal.context().unwrap();
        context
            .navigate(&tab, &format!("{origin}/write"))
            .await
            .unwrap();
        assert_eq!(
            context.tab_info(&tab).await.unwrap().title,
            "stored fixture=kept",
        );
        personal.shutdown().await;
        drop(personal);

        for (dir, expected) in [("shell", "stored fixture=kept"), ("other", "empty")] {
            let mut personal = Personal::new(state.path().join(dir));
            let tab = personal.open().await.unwrap();
            let context = personal.context().unwrap();
            context
                .navigate(&tab, &format!("{origin}/read"))
                .await
                .unwrap();
            assert_eq!(context.tab_info(&tab).await.unwrap().title, expected);
            personal.close(&tab).await.unwrap();
        }
    }

    #[tokio::test]
    async fn a_crashed_browser_is_replaced_on_the_next_open() {
        let state = tempfile::tempdir().unwrap();
        let mut personal = Personal::new(state.path().to_path_buf());
        personal.open().await.unwrap();
        let before = Arc::clone(personal.context().unwrap());
        let pid = personal.running.as_ref().unwrap().engine.pid().to_string();
        let status = Command::new("kill").args(["-KILL", &pid]).status().unwrap();
        assert!(status.success());

        tokio::time::timeout(Duration::from_secs(10), async {
            while !personal.exited() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the killed browser disconnected");
        assert!(personal.context().is_none());
        let tab = personal.open().await.unwrap();
        let context = personal.context().unwrap();
        assert!(!Arc::ptr_eq(&before, context));
        assert_eq!(context.tab_info(&tab).await.unwrap().url, "about:blank",);
        personal.close(&tab).await.unwrap();
    }

    async fn storage_fixture() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut stream = BufReader::new(stream);
                    let mut request = String::new();
                    if stream.read_line(&mut request).await.is_err() {
                        return;
                    }
                    let set = if request.starts_with("GET /write ") {
                        "localStorage.setItem('test', 'stored'); document.cookie = 'fixture=kept; Max-Age=3600';"
                    } else {
                        ""
                    };
                    let body = format!(
                        "<script>{set}\ndocument.title = (localStorage.getItem('test') || 'empty') + (document.cookie ? ' ' + document.cookie : '');</script>"
                    );
                    let reply = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(reply.as_bytes()).await;
                });
            }
        });
        origin
    }
}
