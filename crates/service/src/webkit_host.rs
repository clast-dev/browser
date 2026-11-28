//! WebKit workspaces: a hosted workspace whose host is the Mac app, which
//! keeps its tabs running with no window the person sees
//! (`docs/view-hosting.md`, "Hidden WebKit tabs").
//!
//! The service hands the workspace's host token to the app over the app's
//! one-instance socket (`browser.shell.sock` beside the service socket; the
//! shell's `instance` module owns that protocol) as one `host <token>`
//! line. The token never goes on a command line or into the environment.
//! When no app answers, the service starts `clast-browser-shell
//! --engine-host` from beside its own binary, which runs windowless, and
//! sends the line again once it listens.
//!
//! The app is not the service's child to keep: it may also be the person's
//! own shell, and it outlives the service. If it goes away, the
//! workspace's calls answer `host_unavailable`, as for any hosted
//! workspace whose app quit.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::time::Instant;

/// How long a started app gets to listen on its instance socket.
const LISTEN_WITHIN: Duration = Duration::from_secs(20);
/// How long one handoff waits for the app's answer.
const ANSWER_WITHIN: Duration = Duration::from_secs(3);

/// How the service reaches the Mac app.
#[derive(Clone, Debug)]
pub(crate) struct Launcher {
    /// The app's one-instance socket.
    pub instance: PathBuf,
    /// The app's binary, started with `--engine-host` when nothing answers.
    pub app: PathBuf,
    /// The service socket and state directory the started app uses.
    pub socket: PathBuf,
    pub state_dir: Option<PathBuf>,
    /// How long a started app gets to listen on its instance socket.
    pub listen_within: Duration,
    /// How long the app gets to attach once it took the workspace.
    pub attach_within: Duration,
}

impl Launcher {
    /// The launcher for a service on `socket`, with the app `app`: the
    /// instance socket is the shell's, `browser.sock` → `browser.shell.sock`.
    pub(crate) fn new(app: PathBuf, socket: PathBuf, state_dir: Option<PathBuf>) -> Self {
        Self {
            instance: socket.with_extension("shell.sock"),
            app,
            socket,
            state_dir,
            listen_within: LISTEN_WITHIN,
            attach_within: crate::firefox_host::ATTACH_WITHIN,
        }
    }

    /// Asks the app to host the workspace whose host token is `token`,
    /// starting the app first when none answers. Returns once the app took
    /// the request; it attaches on its own after that.
    pub(crate) async fn hand(&self, token: &str) -> Result<(), String> {
        if send(&self.instance, token).await.is_ok() {
            return Ok(());
        }
        self.start()
            .map_err(|e| format!("start {}: {e}", self.app.display()))?;
        let deadline = Instant::now() + self.listen_within;
        loop {
            match send(&self.instance, token).await {
                Ok(()) => return Ok(()),
                Err(e) if Instant::now() >= deadline => {
                    return Err(format!("the app did not take the workspace: {e}"));
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
            }
        }
    }

    /// Starts the app windowless, in its own process group so it outlives
    /// this service. Not waited for: it runs until it quits.
    fn start(&self) -> std::io::Result<()> {
        use std::os::unix::process::CommandExt as _;
        let mut command = std::process::Command::new(&self.app);
        command
            .arg("--engine-host")
            .env("CLAST_BROWSER_SOCKET", &self.socket)
            .env_remove("CLAST_BROWSER_TOKEN")
            .env_remove("CLAST_BROWSER_HOST_TOKEN")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            // Its errors go to the service log.
            .stderr(Stdio::inherit())
            .process_group(0);
        if let Some(dir) = &self.state_dir {
            command.env("CLAST_BROWSER_STATE_DIR", dir);
        }
        let mut child = command.spawn()?;
        // Reaped off the runtime: the app may run for days.
        std::thread::spawn(move || child.wait());
        Ok(())
    }
}

/// One `host <token>` request on the app's instance socket; `ok` is taken.
async fn send(instance: &Path, token: &str) -> Result<(), String> {
    let exchange = async {
        let mut stream = UnixStream::connect(instance)
            .await
            .map_err(|e| e.to_string())?;
        stream
            .write_all(format!("host {token}\n").as_bytes())
            .await
            .map_err(|e| e.to_string())?;
        let mut reply = String::new();
        BufReader::new(stream)
            .read_line(&mut reply)
            .await
            .map_err(|e| e.to_string())?;
        match reply.trim_end() {
            "ok" => Ok(()),
            other => Err(format!("the app answered {other:?}")),
        }
    };
    tokio::time::timeout(ANSWER_WITHIN, exchange)
        .await
        .unwrap_or_else(|_| Err("the app did not answer".to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::UnixListener;

    #[tokio::test]
    async fn the_instance_socket_is_the_shells() {
        let launcher = Launcher::new(
            "/a/clast-browser-shell".into(),
            "/s/browser.sock".into(),
            None,
        );
        assert_eq!(launcher.instance, Path::new("/s/browser.shell.sock"));
    }

    #[tokio::test]
    async fn a_running_app_takes_the_token_on_one_line() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("browser.sock");
        let launcher = Launcher::new(dir.path().join("missing-app"), socket, None);
        let listener = UnixListener::bind(&launcher.instance).unwrap();
        let app = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let mut line = String::new();
            BufReader::new(read).read_line(&mut line).await.unwrap();
            write.write_all(b"ok\n").await.unwrap();
            line
        });
        launcher.hand("abc").await.unwrap();
        assert_eq!(app.await.unwrap(), "host abc\n");
    }

    #[tokio::test]
    async fn an_app_that_refuses_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("browser.sock");
        let instance = socket.with_extension("shell.sock");
        let listener = UnixListener::bind(&instance).unwrap();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let _ = stream.write_all(b"unknown request\n").await;
            }
        });
        assert!(send(&instance, "abc").await.is_err());
    }
}
