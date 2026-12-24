//! WebKit workspaces: a hosted workspace whose host is the Mac app, which
//! keeps its tabs running with no window the person sees
//! (`docs/view-hosting.md`, "Hidden WebKit tabs").
//!
//! The service hands the workspace's host token to the app over the app's
//! one-instance socket (`browser.shell.sock` beside the service socket; its
//! requests are the SDK's `host::AppRequest`) as one `host <token>`
//! line. The token never goes on a command line or into the environment.
//! When no app answers, the service starts `clast-browser-shell
//! --engine-host` from beside its own binary, which runs windowless, and
//! sends the line again once it listens.
//! Visible pairing uses the same socket to send `open`, starting the app
//! with `--background` when needed.
//!
//! A registered app ([`crate::browser_app`]) takes that place with its own
//! program, arguments and socket.
//!
//! The app is not the service's child to keep: it may also be the person's
//! own shell, and it outlives the service. If it goes away, the
//! workspace's next call hands it to an app again; the workspace's
//! persistent store, named on the `host` line, keeps its site data.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use clast_browser_os::local::Stream;
use clast_browser_protocol::BrowserApp;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::time::Instant;

/// How long a started app gets to listen on its instance socket.
const LISTEN_WITHIN: Duration = Duration::from_secs(20);
/// How long one handoff waits for the app's answer.
const ANSWER_WITHIN: Duration = Duration::from_secs(3);
/// How long the app gets to remove a store and answer `gone`; it gives up
/// itself before that and answers `kept`.
const FORGET_WITHIN: Duration = Duration::from_secs(25);

const REFUSED: &str = "the app refused the request";
const HUNG_UP: &str = "the app hung up";

/// How the service reaches the Mac app, or the registered one.
#[derive(Clone, Debug)]
pub(crate) struct Launcher {
    /// The app's one-instance socket.
    pub instance: PathBuf,
    /// The app's binary, started windowless when nothing answers.
    pub app: PathBuf,
    /// A registered app's arguments; the Mac app gets a flag per request.
    registered: Option<Vec<String>>,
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
            registered: None,
            socket,
            state_dir,
            listen_within: LISTEN_WITHIN,
            attach_within: crate::firefox_host::ATTACH_WITHIN,
        }
    }

    /// The launcher for `app` in place of the Mac app.
    pub(crate) fn registered(self, app: &BrowserApp) -> Self {
        Self {
            instance: app.socket.clone(),
            app: app.program.clone(),
            registered: Some(app.args.clone()),
            ..self
        }
    }

    /// Asks the app to host the workspace whose host token is `token`, with
    /// its site data in persistent store `store` when given, starting the
    /// app first when none answers. Returns once the app took the request;
    /// it attaches on its own after that.
    pub(crate) async fn hand(&self, token: &str, store: Option<&str>) -> Result<(), String> {
        let line = match store {
            Some(store) => format!("host {token} {store}"),
            None => format!("host {token}"),
        };
        self.deliver(&line, "--engine-host").await
    }

    /// Shows a window without making the app active. The app attaches
    /// and advertises the workspace after it acknowledges the request.
    pub(crate) async fn open(&self) -> Result<(), String> {
        self.deliver("open", "--background").await
    }

    async fn deliver(&self, line: &str, launch_arg: &str) -> Result<(), String> {
        // Another copy of an app that says no would say the same. The Mac app
        // refuses only while it quits, and a new one then takes its place.
        let refused = |e| self.registered.is_some() && e == REFUSED;
        match send(&self.instance, line).await {
            Ok(()) => return Ok(()),
            Err(e) if refused(e) => {
                return Err(format!("{} refused the request", self.app.display()));
            }
            Err(_) => {}
        }
        if self.registered.is_some() && !self.app.is_file() {
            return Err(format!(
                "the registered browser app {} is missing; register it again with `clast-browser app set`, or go back to Clast Browser with `clast-browser app reset`",
                self.app.display()
            ));
        }
        #[cfg(target_os = "macos")]
        if self.app.is_file() {
            check_gui_login().await?;
        }
        self.start(launch_arg)
            .map_err(|e| format!("could not start {}: {e}", self.app.display()))?;
        let deadline = Instant::now() + self.listen_within;
        loop {
            match send(&self.instance, line).await {
                Ok(()) => return Ok(()),
                Err(e) if refused(e) || Instant::now() >= deadline => {
                    return Err(match self.registered {
                        Some(_) => format!("{} did not take the request: {e}", self.app.display()),
                        None => format!("the app did not take the request: {e}"),
                    });
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
            }
        }
    }

    /// Starts the app windowless, in its own process group so it outlives
    /// this service. Not waited for: it runs until it quits.
    fn start(&self, launch_arg: &str) -> std::io::Result<()> {
        let mut command = std::process::Command::new(&self.app);
        match &self.registered {
            Some(args) => command.args(args),
            None => command.arg(launch_arg),
        };
        command
            .env("CLAST_BROWSER_SOCKET", &self.socket)
            .env_remove("CLAST_BROWSER_TOKEN")
            .env_remove("CLAST_BROWSER_HOST_TOKEN")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            // Its errors go to the service log.
            .stderr(Stdio::inherit());
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        if let Some(dir) = &self.state_dir {
            command.env("CLAST_BROWSER_STATE_DIR", dir);
        }
        let mut child = command.spawn()?;
        // Reaped off the runtime: the app may run for days.
        std::thread::spawn(move || child.wait());
        Ok(())
    }

    /// Tells a running app to delete persistent store `store`, whose
    /// workspace ended while no app hosted it. Starts no app: with none
    /// running, the store stays on disk. Whether the app said the store is
    /// gone; `None` when no app answered.
    pub(crate) async fn forget(&self, store: &str) -> Option<bool> {
        let line = format!("forget {store}");
        let reply = exchange(&self.instance, &line, user(), FORGET_WITHIN).await;
        reply.ok().map(|reply| reply == "gone")
    }
}

/// Whether the app's WebKit keeps a store across runs: from macOS 14. Before
/// it the app hosts a workspace with a store that goes when it quits.
#[cfg(target_os = "macos")]
pub(crate) fn persistent_stores() -> bool {
    let mut version = [0u8; 32];
    let mut len = version.len();
    // SAFETY: `version` is valid for `len` bytes, the name is
    // NUL-terminated, and nothing is set.
    let read = unsafe {
        libc::sysctlbyname(
            c"kern.osproductversion".as_ptr(),
            version.as_mut_ptr().cast(),
            &raw mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    let text = String::from_utf8_lossy(&version);
    read == 0 && keeps_stores(&text)
}

/// The app runs on macOS only; a stand-in for it elsewhere is a test's.
#[cfg(not(target_os = "macos"))]
pub(crate) fn persistent_stores() -> bool {
    true
}

#[cfg(any(target_os = "macos", all(test, unix)))]
fn keeps_stores(version: &str) -> bool {
    let major = version.split('.').next().unwrap_or_default();
    major
        .trim_end_matches('\0')
        .parse()
        .is_ok_and(|m: u32| m >= 14)
}

/// A daemon outside a user's graphical login may still be able to spawn
/// the binary, but the app cannot host views without a GUI session.
#[cfg(target_os = "macos")]
async fn check_gui_login() -> Result<(), String> {
    // SAFETY: geteuid(2) cannot fail.
    let domain = format!("gui/{}", unsafe { libc::geteuid() });
    let status = tokio::process::Command::new("/bin/launchctl")
        .args(["print", &domain])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .map_err(|e| format!("could not check for a macOS GUI login session: {e}"))?;
    if !status.success() {
        return Err("no macOS GUI login session is available for the service user".into());
    }
    Ok(())
}

/// One request line on the app's instance socket; `ok` is accepted.
async fn send(instance: &Path, line: &str) -> Result<(), &'static str> {
    send_to(instance, line, user()).await
}

/// The user the service runs as.
#[cfg(unix)]
fn user() -> u32 {
    // SAFETY: geteuid(2) cannot fail.
    unsafe { libc::geteuid() }
}

#[cfg(unix)]
fn user_of(app: &Stream) -> Option<u32> {
    app.peer_cred().ok().map(|peer| peer.uid())
}

/// Windows users have no number, and connecting there already refuses
/// another user's listener.
#[cfg(windows)]
fn user() -> u32 {
    0
}

#[cfg(windows)]
fn user_of(_: &Stream) -> Option<u32> {
    Some(user())
}

/// [`send`], to a listener that must run as `uid`: a host token goes to no
/// other user's process. Errors are fixed text, never the peer's words.
async fn send_to(instance: &Path, line: &str, uid: u32) -> Result<(), &'static str> {
    match exchange(instance, line, uid, ANSWER_WITHIN).await?.as_str() {
        "ok" => Ok(()),
        "" => Err(HUNG_UP),
        _ => Err(REFUSED),
    }
}

/// Sends `line` to the app's listener, which must run as `uid`, and returns
/// its answer within `within`. The answer is only compared, never logged.
async fn exchange(
    instance: &Path,
    line: &str,
    uid: u32,
    within: Duration,
) -> Result<String, &'static str> {
    let exchange = async {
        let mut stream = Stream::connect(instance)
            .await
            .map_err(|_| "no app listens")?;
        if user_of(&stream).ok_or("the app's user is unknown")? != uid {
            return Err("the listener is another user's");
        }
        stream
            .write_all(format!("{line}\n").as_bytes())
            .await
            .map_err(|_| HUNG_UP)?;
        let mut reply = String::new();
        BufReader::new(stream)
            .read_line(&mut reply)
            .await
            .map_err(|_| HUNG_UP)?;
        Ok(reply.trim_end().to_owned())
    };
    tokio::time::timeout(within, exchange)
        .await
        .unwrap_or(Err("the app did not answer"))
}

// The app runs on macOS; its stand-ins here are shell scripts.
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use tokio::net::UnixListener;

    #[test]
    fn stores_are_kept_from_macos_14() {
        for (version, keeps) in [
            ("13.7.1\0\0", false),
            ("14\0", true),
            ("26.1\0", true),
            ("\0", false),
        ] {
            assert_eq!(keeps_stores(version), keeps, "{version}");
        }
    }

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
    async fn a_running_app_takes_each_request_on_one_line() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("browser.sock");
        let launcher = Launcher::new(dir.path().join("missing-app"), socket, None);
        let listener = UnixListener::bind(&launcher.instance).unwrap();
        let app = tokio::spawn(async move {
            let mut lines = Vec::new();
            for _ in 0..4 {
                let (stream, _) = listener.accept().await.unwrap();
                let (read, mut write) = stream.into_split();
                let mut line = String::new();
                BufReader::new(read).read_line(&mut line).await.unwrap();
                write.write_all(b"ok\n").await.unwrap();
                lines.push(line);
            }
            lines
        });
        launcher.hand("abc", None).await.unwrap();
        launcher.hand("abc", Some("0f")).await.unwrap();
        launcher.forget("0f").await;
        launcher.open().await.unwrap();
        assert_eq!(
            app.await.unwrap(),
            ["host abc\n", "host abc 0f\n", "forget 0f\n", "open\n"]
        );
    }

    #[tokio::test]
    async fn opening_starts_a_background_app_then_sends_open() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("browser.sock");
        let app = dir.path().join("app");
        let args = dir.path().join("args");
        std::fs::write(
            &app,
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$CLAST_BROWSER_STATE_DIR/args\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&app, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        let launcher = Launcher::new(app, socket, Some(dir.path().to_owned()));
        let instance = launcher.instance.clone();
        let app = async {
            let mut contents = String::new();
            while contents.is_empty() {
                contents = std::fs::read_to_string(&args).unwrap_or_default();
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert_eq!(contents, "--background\n");
            let listener = UnixListener::bind(instance).unwrap();
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let mut line = String::new();
            BufReader::new(read).read_line(&mut line).await.unwrap();
            assert_eq!(line, "open\n");
            write.write_all(b"ok\n").await.unwrap();
            Ok::<(), String>(())
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::try_join!(launcher.open(), app)
        })
        .await
        .expect("the background app accepts the open request")
        .unwrap();
    }

    #[tokio::test]
    async fn forget_starts_no_app() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("browser.sock");
        let app = dir.path().join("app");
        let started = dir.path().join("started");
        std::fs::write(&app, format!("#!/bin/sh\ntouch {}\n", started.display())).unwrap();
        std::fs::set_permissions(&app, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        Launcher::new(app, socket, None).forget("0f").await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!started.exists(), "forget started the app");
    }

    #[tokio::test]
    async fn an_app_that_refuses_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("browser.sock");
        let instance = socket.with_extension("shell.sock");
        let listener = UnixListener::bind(&instance).unwrap();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let _ = stream.write_all(b"page text \x1b[31m\n").await;
            }
        });
        // Fixed text: nothing the listener wrote reaches the service log.
        assert_eq!(
            send(&instance, "abc").await,
            Err("the app refused the request")
        );
    }

    #[tokio::test]
    async fn another_users_listener_never_gets_the_token() {
        let dir = tempfile::tempdir().unwrap();
        let instance = dir.path().join("browser.shell.sock");
        let listener = UnixListener::bind(&instance).unwrap();
        let heard = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut heard = Vec::new();
            let _ = tokio::io::AsyncReadExt::read_to_end(&mut stream, &mut heard).await;
            heard
        });
        // SAFETY: geteuid(2) cannot fail.
        let other = unsafe { libc::geteuid() }.wrapping_add(1);
        assert_eq!(
            send_to(&instance, "abc", other).await,
            Err("the listener is another user's")
        );
        assert!(heard.await.unwrap().is_empty(), "no byte was written");
    }
}
