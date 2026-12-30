//! A service on another machine, reached by running `clast-browser bridge`
//! there through the system's `ssh`.

use std::ffi::{OsStr, OsString};
use std::process::Stdio;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt as _};
use tokio::process::{Child, Command};
use tokio::sync::Mutex;
use tokio::time::timeout;

use crate::v4::{Pulse, refuses_v4};
use crate::{
    Client, Endpoint, Error, ErrorBody, ErrorCode, MultiplexClient, RemoteFailure, Result,
    SessionInfo, Tab, TabSummary, Watch,
};

/// The bridge ends a connection that says nothing for `limit`, and so does
/// this side.
const PULSE: Pulse = Pulse {
    every: Duration::from_secs(10),
    limit: Duration::from_secs(30),
};

/// Signing in and starting the service there take a while.
const CONNECT_WITHIN: Duration = Duration::from_secs(60);

/// How long `ssh` gets to end by itself.
const END_WITHIN: Duration = Duration::from_secs(5);

/// Reading the person's SSH configuration connects to nothing.
const CONFIGURED_WITHIN: Duration = Duration::from_secs(5);

/// The end of what `ssh` and the server's command said, to tell what failed.
/// A `clast-browser` that does not know `bridge` says several kilobytes.
const MAX_SAID: usize = 64 << 10;

/// The end of that for the person.
const MAX_TOLD: usize = 1 << 10;

/// Every forwarding off, no terminal, no question to anyone, and nothing
/// else that writes to its output. Everything else is as the person
/// configured it, but for sharing one connection between `ssh` commands: this
/// one would keep theirs open with all it forwards, and theirs would end with
/// this one.
const SSH_OPTIONS: &[&str] = &[
    "-T",
    "-a",
    "-x",
    "-oBatchMode=yes",
    "-oClearAllForwardings=yes",
    "-oTunnel=no",
    "-oControlMaster=no",
    "-oControlPath=none",
    "-oRemoteCommand=none",
    "-oPermitLocalCommand=no",
    // Not `LogLevel`: only this also goes to the `ssh` of a jump host.
    "-v",
];

/// What `-v` has `ssh` say once a server is ready to hear who signs in, and
/// once it let them in. A jump host comes first with both.
const SIGNING_IN: &str = "debug1: SSH2_MSG_SERVICE_ACCEPT received";
const SIGNED_IN: &str = "Authenticated to ";
/// The same, from before OpenSSH 8.7.
const SUCCEEDED: &str = "debug1: Authentication succeeded ";

/// The end of a sign-in that was refused. It also comes from the `ssh` of a
/// `ProxyCommand`, which does not say the rest.
const REFUSED: &str = ": Permission denied (";

/// How the lines begin that `ssh` says only because of `-v`. What a server
/// says before the sign-in stays: it can name a page to sign in on.
const VERBOSE: &[&str] = &[
    "debug1: ",
    "OpenSSH_",
    "Warning: Permanently added ",
    SIGNED_IN,
    "Transferred: sent ",
    "Bytes per second: sent ",
];

/// The browser service on another machine, as the login of an SSH
/// destination uses it.
///
/// It runs the system's `ssh` with the person's configuration, keys and
/// host key checks, and asks for nothing: a login that needs a password
/// typed fails. The server needs `clast-browser` with its `bridge` command.
///
/// Unlike an [`Endpoint`] it has nothing that starts, stops or installs a
/// service, makes a workspace or registers this program as a host: those
/// belong to the server. The bridge there starts the service as every
/// `clast-browser` command does.
///
/// Clones share one connection for calls and watches, opened by the first of
/// them and again after it was lost.
#[derive(Clone)]
pub struct RemoteEndpoint {
    server: String,
    browser: String,
    ssh: OsString,
    ssh_args: Vec<OsString>,
    /// The id of the only session this is for, and when it was made.
    session: Option<(String, u64)>,
    shared: Arc<Mutex<Option<MultiplexClient>>>,
}

impl std::fmt::Debug for RemoteEndpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteEndpoint")
            .field("server", &self.server)
            .finish_non_exhaustive()
    }
}

impl RemoteEndpoint {
    /// `server` is what `ssh` takes: a host name or a `Host` of the person's
    /// SSH configuration, optionally with `user@`. Nothing connects yet.
    pub fn new(server: &str) -> Result<Self> {
        let odd = |c: char| c.is_whitespace() || c.is_control();
        if server.is_empty() || server.starts_with('-') || server.contains(odd) {
            return Err(Error::Remote {
                reason: RemoteFailure::Ssh,
                message: format!("{server:?} is not a host that ssh can connect to"),
            });
        }
        Ok(Self {
            server: server.to_owned(),
            browser: "clast-browser".into(),
            ssh: "ssh".into(),
            ssh_args: Vec::new(),
            session: None,
            shared: Arc::default(),
        })
    }

    /// Where `clast-browser` is on the server, when it is not on the `PATH`
    /// of a command run over SSH. A leading `~/` is the login's home.
    pub fn with_browser(mut self, path: &str) -> Self {
        self.browser = in_shell(path);
        self.shared = Arc::default();
        self
    }

    /// Runs `program` with `args` before its own arguments instead of the
    /// `ssh` on the `PATH`. As `ssh` takes the first value of an option,
    /// `-oControlPath=...` here joins a connection the person shares, which a
    /// login with a second factor may need. It then stays open, with what it
    /// forwards, as long as this endpoint uses it.
    pub fn with_ssh(
        mut self,
        program: impl AsRef<OsStr>,
        args: impl IntoIterator<Item = impl Into<OsString>>,
    ) -> Self {
        self.ssh = program.as_ref().to_owned();
        self.ssh_args = args.into_iter().map(Into::into).collect();
        self.shared = Arc::default();
        self
    }

    /// For the session `id` made at `created_ms` ([`SessionInfo::created_ms`])
    /// and no other: each connection this hands out has it. A service that
    /// restarted, or another one that the destination leads to by now, can
    /// have given the id to a later session; every call then fails with
    /// [`ErrorCode::UnknownSession`].
    pub fn for_session(mut self, id: &str, created_ms: u64) -> Self {
        self.session = Some((id.to_owned(), created_ms));
        self
    }

    /// The SSH destination, as given to [`RemoteEndpoint::new`].
    pub fn server(&self) -> &str {
        &self.server
    }

    /// The login on the server that `ssh` uses, as the person's SSH
    /// configuration has it: whose sessions this lists. It connects to
    /// nothing. `None` when `ssh` does not say.
    pub async fn login(&self) -> Option<String> {
        let mut command = Command::new(&self.ssh);
        command
            .args(&self.ssh_args)
            .args(["-G", "--", &self.server])
            .stdin(Stdio::null())
            .kill_on_drop(true);
        #[cfg(windows)]
        command.creation_flags(CREATE_NO_WINDOW);
        let said = timeout(CONFIGURED_WITHIN, command.output()).await.ok()?;
        let said = said.ok().filter(|said| said.status.success())?;
        let options = String::from_utf8_lossy(&said.stdout);
        let login = options
            .lines()
            .find_map(|line| line.strip_prefix("user "))?;
        Some(login.trim().to_owned()).filter(|login| !login.is_empty())
    }

    /// Whether the shared connection is there now, so that a call or a watch
    /// signs in nobody. It opens none.
    pub fn is_connected(&self) -> bool {
        // Locked: another call connects right now.
        let shared = self.shared.try_lock();
        shared.is_ok_and(|shared| shared.as_ref().is_some_and(|client| !client.is_lost()))
    }

    /// As [`Endpoint::list_sessions`].
    pub async fn list_sessions(&self) -> Result<Vec<SessionInfo>> {
        self.shared().await?.browser().list_sessions().await
    }

    /// As [`Endpoint::session_tabs`].
    pub async fn session_tabs(&self, session: &str) -> Result<Vec<TabSummary>> {
        self.shared().await?.browser().session_tabs(session).await
    }

    /// As [`Endpoint::watch`], on the shared connection.
    pub async fn watch(&self, session: &str, tab: &Tab) -> Result<Watch> {
        Watch::open(self.shared().await?, session, tab).await
    }

    /// As [`Endpoint::for_person`], on the shared connection: every call of
    /// the client is to the service that answered its first one.
    pub async fn for_person(&self) -> Result<Client> {
        self.shared().await
    }

    /// As [`Endpoint::driver`]: a connection of its own, which gives the tab
    /// it drives back when it closes.
    pub async fn driver(&self) -> Result<Client> {
        self.with_session(self.connect().await?).await
    }

    async fn with_session(&self, connected: MultiplexClient) -> Result<Client> {
        let mut client = Client::multiplexed(connected);
        if let Some((id, created_ms)) = &self.session {
            let list = client.browser().list_sessions().await?;
            let same = |s: &SessionInfo| s.id == *id && s.created_ms == *created_ms;
            if !list.iter().any(same) {
                return Err(Error::Service(ErrorBody {
                    code: ErrorCode::UnknownSession,
                    message: format!("session {id} ended"),
                }));
            }
        }
        Ok(client)
    }

    async fn shared(&self) -> Result<Client> {
        let mut shared = self.shared.lock().await;
        let connected = match shared.take().filter(|client| !client.is_lost()) {
            Some(client) => client,
            None => self.connect().await?,
        };
        *shared = Some(connected.clone());
        drop(shared);
        self.with_session(connected).await
    }

    async fn connect(&self) -> Result<MultiplexClient> {
        let mut ssh = Ssh(self.start()?);
        let (Some(input), Some(output), Some(errors)) =
            (ssh.0.stdin.take(), ssh.0.stdout.take(), ssh.0.stderr.take())
        else {
            unreachable!("piped");
        };
        let said = Said::default();
        let listening = tokio::spawn(said.clone().listen(errors));
        // The bridge puts the owner token in on the server.
        let greeted = MultiplexClient::greet(output, input, "", Some(PULSE));
        let error = match timeout(CONNECT_WITHIN, greeted).await {
            Ok(Ok((client, run))) => {
                tokio::spawn(async move {
                    run.await;
                    ssh.end().await;
                });
                return Ok(client);
            }
            Ok(Err(error)) => Some(error),
            Err(_) => None,
        };
        // Both ends of the pipes are gone, so it ends, unless it still
        // tries to connect.
        let code = match error {
            Some(_) => ssh.end().await,
            None => None,
        };
        drop(ssh);
        let _ = timeout(END_WITHIN, listening).await;
        Err(self.failed(error, code, said.signing_in(), &said.text()))
    }

    fn start(&self) -> Result<Child> {
        let mut command = Command::new(&self.ssh);
        command
            .args(&self.ssh_args)
            .args(SSH_OPTIONS)
            .args(["--", &self.server, &self.command()])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // `BatchMode` is not passed on to the `ssh` of a jump host. It
            // has no window and no terminal to ask in either.
            .env("SSH_ASKPASS_REQUIRE", "never")
            .kill_on_drop(true);
        #[cfg(windows)]
        command.creation_flags(CREATE_NO_WINDOW);
        #[cfg(unix)]
        // SAFETY: setsid is async-signal-safe and touches no memory.
        unsafe {
            command.pre_exec(|| match libc::setsid() {
                -1 => Err(std::io::Error::last_os_error()),
                _ => Ok(()),
            });
        }
        #[cfg(unix)]
        clast_browser_os::process::ready_to_fork();
        command.spawn().map_err(|e| Error::Remote {
            reason: RemoteFailure::Ssh,
            message: format!(
                "could not start {}: {e}; connecting to {} needs the OpenSSH client",
                self.ssh.display(),
                self.server
            ),
        })
    }

    /// What the server's shell runs.
    fn command(&self) -> String {
        let limit = PULSE.limit.as_secs();
        format!(
            "{} bridge --silence-limit {limit} --newest-picture",
            self.browser
        )
    }

    /// Why there is no connection: `error` of the greeting, `None` when the
    /// time ran out, with the exit code of `ssh`, whether it was still
    /// `signing_in`, and what was `said`.
    fn failed(
        &self,
        error: Option<Error>,
        code: Option<i32>,
        signing_in: bool,
        said: &str,
    ) -> Error {
        let server = &self.server;
        let no_ssh = match signing_in {
            true => RemoteFailure::SignIn,
            false => RemoteFailure::Ssh,
        };
        let start = said.char_indices().rev().take(MAX_TOLD).last();
        let told = &said[start.map_or(0, |(start, _)| start)..];
        let because = match told {
            "" => String::new(),
            told => format!(": {told}"),
        };
        let (reason, message) = match (error, code) {
            (None, _) => {
                let limit = CONNECT_WITHIN.as_secs();
                let what = match signing_in {
                    true => format!("the sign-in to {server} did not finish"),
                    false => format!("{server} did not answer"),
                };
                (no_ssh, format!("{what} within {limit} seconds{because}"))
            }
            (Some(Error::Rejected(refused)), _) if refuses_v4(&refused) => (
                RemoteFailure::Protocol,
                self.no_common_protocol(&refused.message),
            ),
            (Some(error @ Error::Rejected(_)), _) => return error,
            // `ssh`'s own failures, or something ended it.
            (Some(_), Some(255) | None) => (no_ssh, format!("ssh to {server} failed{because}")),
            // What a shell says of a command it does not find or cannot run.
            // `cmd.exe` and PowerShell have no exit code for it.
            (Some(_), code)
                if matches!(code, Some(126 | 127)) || said.contains("is not recognized as") =>
            {
                let why = format!(
                    "{server} has no clast-browser that a command over SSH can run; install it there or name its path{because}"
                );
                (RemoteFailure::NoBrowser, why)
            }
            (Some(_), Some(2)) if said.contains("usage: clast-browser") => {
                let why = format!("the clast-browser on {server} is too old for this; update it");
                (RemoteFailure::NoBridge, why)
            }
            (Some(Error::Protocol(_)), Some(0)) => {
                let why = format!(
                    "{server} printed something before the browser service answered; what its shell runs at the start must print nothing for a command over SSH"
                );
                (RemoteFailure::Service, why)
            }
            (Some(error), _) => {
                let why = match told {
                    "" => format!(": {error}"),
                    told => format!(". It said: {told}"),
                };
                let why = format!("no browser service answered on {server}{why}");
                (RemoteFailure::Service, why)
            }
        };
        Error::Remote { reason, message }
    }

    /// `refusal` ends with the newest version the service speaks, except
    /// from the oldest ones.
    fn no_common_protocol(&self, refusal: &str) -> String {
        let server = &self.server;
        let newest = refusal.rsplit(' ').next().and_then(|v| v.parse().ok());
        if newest.is_some_and(|newest: u32| newest > clast_browser_protocol::v4::PROTOCOL_VERSION) {
            format!("the browser service on {server} is too new for this; update this computer's")
        } else {
            format!("the browser service on {server} is too old for this; update it there")
        }
    }
}

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// A running `ssh`, which ends with this, and on Unix what it started to get
/// through a jump host.
struct Ssh(Child);

impl Ssh {
    /// Waits for it to end by itself, now that its pipes are gone. A network
    /// that failed without a word would hold it for minutes.
    async fn end(&mut self) -> Option<i32> {
        #[cfg(unix)]
        {
            let ending = async {
                while self.has_ended() == Some(false) {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            };
            timeout(END_WITHIN, ending).await.ok()?;
            // Before the wait below, which gives its number away.
            self.stop_group();
        }
        let ended = timeout(END_WITHIN, self.0.wait()).await.ok()?;
        ended.ok()?.code()
    }

    /// Whether it ended, with its number still its own. `None` once it has
    /// been waited for, which the system does itself in a program that
    /// ignores `SIGCHLD`.
    #[cfg(unix)]
    fn has_ended(&self) -> Option<bool> {
        let id = self.0.id()?;
        // SAFETY: all zeros is a valid `siginfo_t`, which `waitid` fills in
        // when the child ended. `WNOWAIT` leaves the child as it is.
        unsafe {
            let mut info: libc::siginfo_t = std::mem::zeroed();
            let options = libc::WEXITED | libc::WNOWAIT | libc::WNOHANG;
            let known = libc::waitid(libc::P_PID, id, &mut info, options) == 0;
            known.then_some(info.si_signo != 0)
        }
    }

    /// Stops it and what it started and left.
    #[cfg(unix)]
    fn stop_group(&self) {
        // Another process may have its number by now.
        if self.has_ended().is_none() {
            return;
        }
        if let Some(id) = self.0.id().and_then(|id| libc::pid_t::try_from(id).ok()) {
            // SAFETY: only signals the group that `setsid` made for it.
            unsafe { libc::kill(-id, libc::SIGKILL) };
        }
    }
}

#[cfg(unix)]
impl Drop for Ssh {
    fn drop(&mut self) {
        self.stop_group();
    }
}

/// `path` as a shell's word. Double quotes work in `sh`, fish and `cmd.exe`,
/// but in none of them with every character. PowerShell takes neither.
fn in_shell(path: &str) -> String {
    let (home, rest) = match path.strip_prefix("~/") {
        Some(rest) => ("~/", rest),
        None => ("", path),
    };
    let plain = |c: char| c.is_alphanumeric() || r"/\:._-+@".contains(c);
    if rest.chars().all(plain) {
        return path.to_owned();
    }
    if !rest.contains(['$', '`', '"']) && !rest.ends_with('\\') {
        return format!("{home}\"{rest}\"");
    }
    format!("{home}'{}'", rest.replace('\'', r"'\''"))
}

/// What came on standard error, which someone has to read or `ssh` stops.
#[derive(Clone, Default)]
struct Said(Arc<StdMutex<Vec<u8>>>);

impl Said {
    async fn listen(self, mut errors: impl AsyncRead + Unpin) {
        let mut part = [0; 1024];
        while let Ok(n @ 1..) = errors.read(&mut part).await {
            let mut said = self.0.lock().unwrap();
            said.extend_from_slice(&part[..n]);
            let extra = said.len().saturating_sub(MAX_SAID);
            said.drain(..extra);
        }
    }

    /// Whether `ssh` reached a server that did not let it in, yet or at all.
    /// A network that failed on the way says nothing about the sign-in.
    fn signing_in(&self) -> bool {
        let said = self.0.lock().unwrap();
        let text = String::from_utf8_lossy(&said);
        let mut signing_in = false;
        for line in text.lines() {
            if line.contains(REFUSED) {
                return true;
            }
            let ends = [
                "Connection closed by ",
                "Connection reset by ",
                "Connection to ",
            ];
            let lost = line.contains(" port ") && ends.iter().any(|end| line.contains(end));
            let signed_in = line.starts_with(SIGNED_IN) || line.starts_with(SUCCEEDED);
            if line.starts_with(SIGNING_IN) {
                signing_in = true;
            } else if lost || signed_in {
                signing_in = false;
            }
        }
        signing_in
    }

    /// In one line, for a message.
    fn text(&self) -> String {
        let said = self.0.lock().unwrap();
        let text = String::from_utf8_lossy(&said);
        let verbose = |line: &&str| VERBOSE.iter().any(|start| line.starts_with(start));
        let lines = text.lines().filter(|line| !verbose(line));
        let words = lines.flat_map(|l| l.split(|c: char| c.is_whitespace() || c.is_control()));
        words
            .filter(|w| !w.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// A service on this machine or another one, for what a person does with
/// the tabs of its agents.
#[derive(Clone, Debug)]
pub enum AnyEndpoint {
    Local(Endpoint),
    Remote(RemoteEndpoint),
}

impl From<Endpoint> for AnyEndpoint {
    fn from(endpoint: Endpoint) -> Self {
        Self::Local(endpoint)
    }
}

impl From<RemoteEndpoint> for AnyEndpoint {
    fn from(endpoint: RemoteEndpoint) -> Self {
        Self::Remote(endpoint)
    }
}

impl AnyEndpoint {
    /// Every workspace of the service.
    pub async fn list_sessions(&self) -> Result<Vec<SessionInfo>> {
        match self {
            Self::Local(endpoint) => endpoint.list_sessions().await,
            Self::Remote(endpoint) => endpoint.list_sessions().await,
        }
    }

    /// One session's open tabs.
    pub async fn session_tabs(&self, session: &str) -> Result<Vec<TabSummary>> {
        match self {
            Self::Local(endpoint) => endpoint.session_tabs(session).await,
            Self::Remote(endpoint) => endpoint.session_tabs(session).await,
        }
    }

    /// Watches `tab` in the headless session `session` live.
    pub async fn watch(&self, session: &str, tab: &Tab) -> Result<Watch> {
        match self {
            Self::Local(endpoint) => endpoint.watch(session, tab).await,
            Self::Remote(endpoint) => endpoint.watch(session, tab).await,
        }
    }

    /// A connection to drive watched tabs with ([`Endpoint::driver`]).
    pub async fn driver(&self) -> Result<Client> {
        match self {
            Self::Local(endpoint) => endpoint.driver().await,
            Self::Remote(endpoint) => endpoint.driver().await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_destination_is_a_server() {
        for server in ["server", "me@server", "100.64.0.1", "ssh://me@server:2222"] {
            assert_eq!(RemoteEndpoint::new(server).unwrap().server(), server);
        }
        for option in ["", "-oProxyCommand=x", "a b", "a\nb"] {
            assert!(RemoteEndpoint::new(option).is_err(), "{option:?}");
        }
    }

    #[test]
    fn a_path_on_the_server_stays_one_word_of_its_shell() {
        for plain in ["clast-browser", "~/bin/clast-browser", r"C:\Tools\b.exe"] {
            assert_eq!(in_shell(plain), plain);
        }
        assert_eq!(in_shell("~/my apps/b"), "~/\"my apps/b\"");
        let windows = r"C:\Program Files\b.exe";
        assert_eq!(in_shell(windows), format!("\"{windows}\""));
        assert_eq!(in_shell("/a/$(x);'b'"), r"'/a/$(x);'\''b'\'''");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_login_is_the_one_ssh_would_use() {
        let login = |script: &'static str| {
            let remote = RemoteEndpoint::new("devbox").unwrap();
            let remote = remote.with_ssh("/bin/sh", ["-c", script, "ssh"]);
            async move { remote.login().await }
        };
        let says = r#"[ "$*" = "-G -- devbox" ] && printf 'host devbox\nuser deploy\nport 22\n'"#;
        assert_eq!(login(says).await.as_deref(), Some("deploy"));
        assert_eq!(login("echo user deploy; exit 255").await, None);
        assert_eq!(login("echo port 22").await, None);
    }

    #[tokio::test]
    async fn what_ssh_said_is_its_end_in_one_line() {
        let said = Said::default();
        let text = format!("{}\r\n\x1b[31mlast\twords\n", "x".repeat(2 * MAX_SAID));
        said.clone().listen(text.as_bytes()).await;
        let text = said.text();
        assert!(text.ends_with("x [31mlast words"), "{text}");
        assert!(text.len() <= MAX_SAID);
    }

    /// What OpenSSH 10.6 says with `-v`, shortened.
    #[tokio::test]
    async fn a_sign_in_that_fails_is_told_from_a_server_that_is_not_reached() {
        let said = async |lines: &[&str]| {
            let said = Said::default();
            said.clone().listen(lines.join("\r\n").as_bytes()).await;
            (said.signing_in(), said.text())
        };
        let connects = "debug1: Connecting to devbox [100.64.0.1] port 22.";
        let signs_in = "debug1: SSH2_MSG_SERVICE_ACCEPT received";
        let offers = "debug1: Offering public key: k ED25519 SHA256:x agent";
        let signed_in = "Authenticated to devbox ([100.64.0.1]:22) using \"publickey\".";

        let no_route = "ssh: connect to host devbox port 22: No route to host";
        let off = said(&["OpenSSH_9.6p1, OpenSSL 3", connects, no_route]).await;
        assert_eq!(off, (false, no_route.into()));
        assert_eq!(said(&[connects]).await, (false, String::new()));

        let banner = "To authenticate, visit: https://example.com/a";
        let denied = "me@devbox: Permission denied (publickey).";
        let refused = said(&[connects, signs_in, banner, offers, denied]).await;
        assert_eq!(refused, (true, format!("{banner} {denied}")));
        assert!(said(&[connects, signs_in, offers]).await.0);
        for lost in [
            "Connection closed by UNKNOWN port 65535",
            "Connection reset by 100.64.0.1 port 22",
            "Connection to 100.64.0.1 port 22 timed out",
            "ssh_dispatch_run_fatal: Connection to 100.64.0.1 port 22: Broken pipe",
        ] {
            let dropped = said(&[connects, signs_in, offers, lost]).await;
            assert_eq!(dropped, (false, lost.into()));
        }
        // A `ProxyCommand` with an `ssh` of its own.
        let closed = "Connection closed by UNKNOWN port 65535";
        assert!(said(&[denied, closed]).await.0);

        let missing = "sh: clast-browser: not found";
        let sent = "Transferred: sent 3724, received 4184 bytes, in 0.1 seconds";
        let there = said(&[connects, signs_in, offers, signed_in, missing, sent]).await;
        assert_eq!(there, (false, missing.into()));

        // Through a jump host, which let the person in.
        let jumped = [signs_in, signed_in, connects];
        assert!(!said(&jumped).await.0);
        let succeeded = "debug1: Authentication succeeded (publickey).";
        assert!(!said(&[signs_in, succeeded, connects]).await.0);
        assert!(said(&[&jumped[..], &[signs_in, offers]].concat()).await.0);

        let remote = RemoteEndpoint::new("devbox").unwrap();
        let timed_out = |signing_in| remote.failed(None, None, signing_in, "").to_string();
        assert_eq!(
            [false, true].map(timed_out),
            [
                "devbox did not answer within 60 seconds",
                "the sign-in to devbox did not finish within 60 seconds"
            ]
        );
    }

    /// As in a program that ignores `SIGCHLD`: the system may give the number
    /// of such a child to another process at any time.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_child_that_someone_else_waited_for_is_not_signalled() {
        let child = |script| {
            let mut command = Command::new("/bin/sh");
            Ssh(command.args(["-c", script]).spawn().unwrap())
        };
        let mut running = child("exec sleep 60");
        assert_eq!(running.has_ended(), Some(false));
        running.0.kill().await.unwrap();
        assert_eq!(running.has_ended(), None);

        let mut gone = child("exit 3");
        let id = libc::pid_t::try_from(gone.0.id().unwrap()).unwrap();
        // SAFETY: waits for the child of this test.
        unsafe { libc::waitpid(id, std::ptr::null_mut(), 0) };
        assert_eq!(gone.has_ended(), None);
        assert_eq!(timeout(END_WITHIN, gone.end()).await.unwrap(), None);
    }
}
