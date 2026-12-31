//! Where a client finds the service and which token it uses. The MCP adapter
//! and the CLI resolve it the same way, from flags or the environment:
//!
//! | Setting        | Variable                  | Default                                  |
//! | -------------- | ------------------------- | ---------------------------------------- |
//! | state dir      | `CLAST_BROWSER_STATE_DIR` | `$XDG_STATE_HOME/clast-browser`, else `~/.local/state/clast-browser`, on Windows `%LOCALAPPDATA%\clast-browser\state` |
//! | socket         | `CLAST_BROWSER_SOCKET`    | `<state dir>/browser.sock`               |
//! | workspace token| `CLAST_BROWSER_TOKEN`     | none: mint one with `<state dir>/owner-token` |
//! | host token     | `CLAST_BROWSER_HOST_TOKEN`| none: an app that shows a workspace mints one |
//!
//! [`Endpoint::ensure_service`] starts the daemon with the same paths when
//! none answers: `clast-browser serve --socket <socket> --state-dir <state dir>`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use sha2::{Digest as _, Sha256};

use crate::{Client, Ensured, Error, Result, WorkspaceEngine, WorkspaceOptions, start};

/// Converts a caller's engine name into the wire choice. An absent name
/// leaves the service to use its saved default. Explicit `auto` selects
/// the same platform engine as an unconfigured daemon on this host.
pub fn parse_workspace_engine(
    name: Option<&str>,
) -> std::result::Result<Option<WorkspaceEngine>, String> {
    match name {
        None => Ok(None),
        Some("auto") => Ok(Some(if cfg!(target_os = "macos") {
            WorkspaceEngine::Webkit
        } else {
            WorkspaceEngine::Chromium
        })),
        Some("chromium") => Ok(Some(WorkspaceEngine::Chromium)),
        Some("webkit") => Ok(Some(WorkspaceEngine::Webkit)),
        Some("firefox") => Ok(Some(WorkspaceEngine::Firefox)),
        Some(other) => Err(format!(
            "unknown engine {other:?}: use auto, chromium, webkit or firefox"
        )),
    }
}

/// The engine an unattended client names for its private test workspace
/// (#610): `flag`, else `CLAST_BROWSER_ENGINE`. `None`, also for `auto`,
/// means headless Chromium ([`Endpoint::unattended_token`]), never the
/// service's saved engine or a hosted one.
pub fn unattended_engine(
    flag: Option<&str>,
    env: Option<&str>,
) -> std::result::Result<Option<WorkspaceEngine>, String> {
    let named = flag
        .or(env.filter(|v| !v.is_empty()))
        .filter(|v| *v != "auto");
    parse_workspace_engine(named)
}

/// Whether `CLAST_BROWSER_UNATTENDED` asks for an unattended client
/// (#610): set, and neither empty nor `0`.
pub fn unattended_from_env() -> bool {
    std::env::var_os("CLAST_BROWSER_UNATTENDED").is_some_and(|v| !v.is_empty() && v != "0")
}

/// How long an unattended client waits in line for its private test
/// workspace (#628): `CLAST_BROWSER_SESSION_WAIT`, such as `5m`. `None`,
/// also for `off`: it does not wait.
pub fn session_wait_from_env() -> Result<Option<Duration>> {
    match std::env::var("CLAST_BROWSER_SESSION_WAIT") {
        Ok(text) if !text.is_empty() => session_wait(&text).map_err(Error::Protocol),
        _ => Ok(None),
    }
}

fn session_wait(text: &str) -> std::result::Result<Option<Duration>, String> {
    match crate::settings::parse_time(text) {
        Ok(wait) if wait.is_none_or(|w| w <= crate::MAX_SESSION_WAIT) => Ok(wait),
        _ => Err(format!(
            "CLAST_BROWSER_SESSION_WAIT wants a time up to 1h, such as 90s or 5m, or off; got {text:?}"
        )),
    }
}

/// The private test workspace `client` reaches runs `engine`, when its
/// replies say which engine it runs. Its own token is enough: a tab list
/// answers without starting a browser.
#[cfg(feature = "browser")]
async fn check_engine(client: &mut Client, engine: WorkspaceEngine) -> Result<()> {
    client.list_tabs().await?;
    let wanted = format!("{engine:?}").to_ascii_lowercase();
    let runs = client
        .last_identity()
        .and_then(|i| i.engine.as_deref())
        .map(str::to_ascii_lowercase);
    match runs {
        Some(runs) if runs != wanted => Err(Error::Service(crate::ErrorBody {
            code: crate::ErrorCode::BadRequest,
            message: format!(
                "CLAST_BROWSER_TOKEN names a private test workspace on {runs}, not {wanted}; drop the engine choice or make a new one with `clast-browser workspace --unattended --engine {wanted}`"
            ),
        })),
        _ => Ok(()),
    }
}

/// Resolves an engine flag and the calling process's environment. With
/// neither set, the service looks up the saved default at workspace creation.
pub fn workspace_engine_from_env(
    engine: Option<WorkspaceEngine>,
) -> Result<Option<WorkspaceEngine>> {
    if engine.is_some() {
        return Ok(engine);
    }
    let env = std::env::var("CLAST_BROWSER_ENGINE").ok();
    parse_workspace_engine(env.as_deref().filter(|v| !v.is_empty())).map_err(Error::Protocol)
}

#[derive(Clone)]
pub struct Endpoint {
    pub socket: PathBuf,
    /// Where the owner token is. `None` when no state dir is configured and
    /// none can be derived (no `HOME`); only minting a workspace needs it.
    pub state_dir: Option<PathBuf>,
    /// A workspace token. Without one, [`Endpoint::workspace_token`] creates
    /// a new workspace with the owner token from the state dir.
    pub token: Option<String>,
    /// A hosted workspace's host token, for the app that shows it. Without
    /// one, [`Endpoint::hosted_workspace`] creates a new hosted workspace.
    pub host_token: Option<String>,
}

/// Leaves the tokens out: they are credentials.
impl std::fmt::Debug for Endpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let redacted = |t: &Option<String>| t.as_ref().map(|_| "<redacted>");
        f.debug_struct("Endpoint")
            .field("socket", &self.socket)
            .field("state_dir", &self.state_dir)
            .field("token", &redacted(&self.token))
            .field("host_token", &redacted(&self.host_token))
            .finish()
    }
}

/// The tokens an app that shows a hosted workspace needs.
#[derive(Clone)]
pub struct HostedTokens {
    /// Attaches as host and acts for the person.
    pub host_token: String,
    /// The agents' token, for the person to hand out; unknown when the
    /// host token was configured without it.
    pub token: Option<String>,
}

/// Leaves the tokens out: they are credentials.
impl std::fmt::Debug for HostedTokens {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostedTokens").finish_non_exhaustive()
    }
}

impl Endpoint {
    /// From `CLAST_BROWSER_*` variables, falling back to the defaults above.
    /// An explicit socket and token need no state dir and no `HOME`.
    pub fn from_env() -> Result<Self> {
        let var = |name| std::env::var_os(name).filter(|v| !v.is_empty());
        let state_dir = var("CLAST_BROWSER_STATE_DIR")
            .map(PathBuf::from)
            .or_else(default_state_dir);
        let socket = match (var("CLAST_BROWSER_SOCKET"), &state_dir) {
            (Some(socket), _) => PathBuf::from(socket),
            (None, Some(dir)) => dir.join("browser.sock"),
            (None, None) => return Err(no_state_dir()),
        };
        let token = |name| var(name).map(|t| t.to_string_lossy().into_owned());
        Ok(Self {
            socket,
            token: token("CLAST_BROWSER_TOKEN"),
            host_token: token("CLAST_BROWSER_HOST_TOKEN"),
            state_dir,
        })
    }

    /// Starts the service when none answers on the socket, and replaces a
    /// running one of another build that holds no session (how and where
    /// it starts: `README.md`, "Starting the service"). Without a state
    /// dir there is nowhere to start one, so it only reports
    /// [`Ensured::Off`]. A service that speaks no protocol of this client
    /// and keeps sessions fails with [`crate::ErrorCode::ServiceOutdated`].
    pub async fn ensure_service(&self) -> Result<Ensured> {
        self.ensure_service_with(&start::daemon_path()).await
    }

    /// [`Endpoint::ensure_service`] starting `daemon` instead of the
    /// resolved `clast-browser`.
    pub async fn ensure_service_with(&self, daemon: &Path) -> Result<Ensured> {
        match &self.state_dir {
            Some(state_dir) => start::ensure(&self.socket, state_dir, daemon).await,
            None => Ok(Ensured::Off),
        }
    }

    /// The build of the service that answers on the socket
    /// ([`crate::exe_build`], or a bare [`crate::BUILD_ID`] when it runs
    /// inside another program). `None` when none answers, or one from
    /// before builds were reported. Connecting starts the service where the
    /// operating system holds the socket ([`Endpoint::os_holds_socket`]).
    pub async fn service_build(&self) -> Option<String> {
        match start::probe(&self.socket).await {
            Ok(start::Probe::Running(status)) => Some(status.build),
            _ => None,
        }
    }

    /// Whether units from [`Endpoint::install_service`] hold the socket, so
    /// that any connection starts the service.
    pub fn os_holds_socket(&self) -> bool {
        // Units name absolute paths.
        let absolute = |path: &Path| std::path::absolute(path).ok();
        self.state_dir
            .as_deref()
            .and_then(absolute)
            .zip(absolute(&self.socket))
            .is_some_and(|(dir, socket)| crate::unit::installed_daemon(&socket, &dir).is_some())
    }

    /// Why the units from [`Endpoint::install_service`] cannot start the
    /// service: their `clast-browser` is missing or does not run
    /// ([`crate::Error::Binary`]). `None` when it does, or without units.
    /// For a connection that ended without an answer.
    pub async fn installed_service_problem(&self) -> Option<crate::Error> {
        let state_dir = std::path::absolute(self.state_dir.as_deref()?).ok()?;
        let socket = std::path::absolute(&self.socket).ok()?;
        crate::unit::broken(&socket, &state_dir).await
    }

    /// Stops the running service and waits until it is gone, so that
    /// [`Endpoint::ensure_service`] starts a fresh one: how an app restarts
    /// the service to apply startup settings. The workspace of this
    /// endpoint's host token, an app's own hosted workspace, does not keep
    /// the service running and ends with it; any other session refuses the
    /// stop with [`crate::ErrorCode::ServiceBusy`], whose message names
    /// them. A host token that is not a hosted workspace's is
    /// [`crate::ErrorCode::Forbidden`]. Needs the state dir for the owner
    /// token.
    pub async fn stop_service(&self) -> Result<()> {
        let state_dir = self.state_dir.as_deref().ok_or_else(no_state_dir)?;
        let _lock = start::StartLock::take(state_dir).await?;
        let spare = self.host_token.as_deref();
        start::stop(&self.socket, state_dir, spare)
            .await?
            .map_err(Error::Service)
    }

    /// Installs launchd or systemd units that hold the socket and start
    /// `clast-browser serve` on its first connection (#933), and checks that
    /// one does. Returns the files written.
    pub async fn install_service(&self) -> Result<Vec<PathBuf>> {
        self.install_service_with(&start::daemon_path()).await
    }

    /// [`Endpoint::install_service`] for `daemon` instead of the resolved
    /// `clast-browser`.
    pub async fn install_service_with(&self, daemon: &Path) -> Result<Vec<PathBuf>> {
        let state_dir = self.state_dir.as_deref().ok_or_else(no_state_dir)?;
        crate::unit::install(&self.socket, state_dir, daemon).await
    }

    /// Stops and removes the units [`Endpoint::install_service`] wrote,
    /// leaving the state dir. Returns the files removed: none when nothing
    /// was installed.
    pub async fn uninstall_service(&self) -> Result<Vec<PathBuf>> {
        let state_dir = self.state_dir.as_deref().ok_or_else(no_state_dir)?;
        crate::unit::uninstall(&self.socket, state_dir).await
    }

    /// The configured workspace token, or a new workspace's token minted with
    /// the owner token. Each call without a configured token makes a new
    /// workspace, so callers keep the result for reconnects.
    pub async fn workspace_token(&self) -> Result<String> {
        self.workspace_token_on(None).await
    }

    /// [`Endpoint::workspace_token`] with an optional engine for the new
    /// workspace, ahead of the environment and saved default.
    pub async fn workspace_token_on(&self, engine: Option<WorkspaceEngine>) -> Result<String> {
        if let Some(token) = &self.token {
            return Ok(token.clone());
        }
        let engine = workspace_engine_from_env(engine)?;
        Ok(self
            .owner()
            .await?
            .create_workspace_on(WorkspaceOptions {
                engine,
                ..WorkspaceOptions::default()
            })
            .await?
            .token)
    }

    /// Mints a new test workspace, using the owner token even if an agent
    /// token is configured on this endpoint.
    pub async fn test_workspace_token(&self, engine: Option<WorkspaceEngine>) -> Result<String> {
        let engine = workspace_engine_from_env(engine)?;
        Ok(self
            .owner()
            .await?
            .create_workspace_on(
                WorkspaceOptions {
                    engine,
                    ..WorkspaceOptions::default()
                }
                .show_revealed_passwords(),
            )
            .await?
            .token)
    }

    /// [`Endpoint::workspace_token`] for the MCP server: a workspace it
    /// mints is marked `mcp_auto`, so the service ends it once no agent has
    /// been connected for a while.
    /// With `session_key` it is that harness session's workspace, made or
    /// resumed (#926).
    pub async fn auto_workspace_token(&self, session_key: Option<&str>) -> Result<String> {
        self.auto_workspace_token_on(session_key, None).await
    }

    /// [`Endpoint::auto_workspace_token`] with an optional engine for the
    /// new workspace. A resumed workspace keeps its engine.
    pub async fn auto_workspace_token_on(
        &self,
        session_key: Option<&str>,
        engine: Option<WorkspaceEngine>,
    ) -> Result<String> {
        if let Some(token) = &self.token {
            return Ok(token.clone());
        }
        let engine = workspace_engine_from_env(engine)?;
        let mut owner = self.owner().await?;
        let options = WorkspaceOptions {
            engine,
            ..WorkspaceOptions::default()
        };
        Ok(match session_key {
            Some(key) => owner.create_keyed_workspace(key, options).await?.token,
            None => {
                owner
                    .create_workspace_on(options.auto_cleanup())
                    .await?
                    .token
            }
        })
    }

    /// A new agent token for the workspace made for harness session
    /// `session_key`, if one is active or settled (#926); the configured
    /// token when there is one.
    pub async fn resume_session_token(&self, session_key: &str) -> Result<Option<String>> {
        if let Some(token) = &self.token {
            return Ok(Some(token.clone()));
        }
        let grant = self.owner().await?.resume_session(session_key).await?;
        Ok(grant.map(|g| g.token))
    }

    /// The token of a private test workspace for an unattended client
    /// (#610). It never joins a window, resumes a session made without
    /// `private_test` or waits for anyone: a configured token must name a
    /// private test workspace, else the call fails at once. Without one it
    /// makes (or, with `session_key`, resumes) a private test workspace on
    /// `engine`, which ends on its own once no agent has used it for
    /// `sessions.keep_settled`. While the service is at its limit of
    /// sessions or memory it fails at once, or waits in line as long as
    /// [`session_wait_from_env`] says (#628); dropping the call leaves the
    /// line.
    #[cfg(feature = "browser")]
    pub async fn unattended_token(
        &self,
        session_key: Option<&str>,
        engine: Option<WorkspaceEngine>,
    ) -> Result<String> {
        if let Some(token) = &self.token {
            // Refused by the service unless it is an agent token of a
            // private test workspace, before the connection counts.
            let mut client = Client::hello_private(&self.socket, token).await?;
            if let Some(engine) = engine {
                check_engine(&mut client, engine).await?;
            }
            return Ok(token.clone());
        }
        let mut options = WorkspaceOptions::new(engine.unwrap_or(WorkspaceEngine::Chromium))
            .private_test()
            .auto_cleanup();
        let wait = session_wait_from_env()?;
        if let Some(wait) = wait {
            options = options.wait_for_room(wait);
        }
        let mut owner = self.owner().await?;
        // A service from before #610 refuses the operation outright.
        let made = match session_key {
            Some(key) => owner
                .create_keyed_workspace(key, options)
                .await
                .map(|g| g.token),
            None => owner.create_workspace_on(options).await.map(|g| g.token),
        };
        made.map_err(|e| match crate::private_refusal(e) {
            Error::Service(mut full)
                if full.code == crate::ErrorCode::OverBudget && wait.is_none() =>
            {
                full.message
                    .push_str("; set CLAST_BROWSER_SESSION_WAIT=5m to wait in line");
                Error::Service(full)
            }
            e => e,
        })
    }

    /// The private test workspace `workspace` runs `eng configured host
    /// token, else the configured workspace token, else a new Chromium
    /// workspace's host token (which alone may take tabs over).
    pub async fn person_token(&self) -> Result<String> {
        if let Some(token) = self.host_token.as_ref().or(self.token.as_ref()) {
            return Ok(token.clone());
        }
        Ok(self
            .owner()
            .await?
            .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium))
            .await?
            .host_token)
    }

    /// The configured host token, or a new hosted workspace's tokens. An
    /// app resolves this once and uses the host token for both its host and
    /// its ordinary SDK connections; the host handshake checks the
    /// workspace kind.
    pub async fn hosted_workspace(&self) -> Result<HostedTokens> {
        if let Some(host_token) = &self.host_token {
            return Ok(HostedTokens {
                host_token: host_token.clone(),
                token: self.token.clone(),
            });
        }
        // A configured agents' token names a workspace this app cannot
        // host; never swap it for a new one behind the person's back.
        if self.token.is_some() {
            return Err(Error::Protocol(
                "CLAST_BROWSER_TOKEN alone cannot host a workspace; set CLAST_BROWSER_HOST_TOKEN to reopen it, or unset both for a new one"
                    .into(),
            ));
        }
        let grant = self
            .owner()
            .await?
            .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Hosted))
            .await?;
        Ok(HostedTokens {
            host_token: grant.host_token,
            token: Some(grant.token),
        })
    }

    /// The running service's effective settings, read with the owner token.
    #[cfg(feature = "browser")]
    pub async fn settings(&self) -> Result<Vec<crate::settings::Setting>> {
        self.owner().await?.browser().settings().await
    }

    /// Registers this process as the service's profile host with the owner
    /// token (`ProfileHost::attach`).
    #[cfg(feature = "browser")]
    pub async fn attach_profile(&self) -> Result<crate::ProfileHost> {
        crate::ProfileHost::attach(self.owner().await?).await
    }

    /// Every workspace, read with the owner token.
    #[cfg(feature = "browser")]
    pub async fn list_sessions(&self) -> Result<Vec<crate::SessionInfo>> {
        self.owner().await?.browser().list_sessions().await
    }

    /// The requests for a workspace that wait in line, read with the owner
    /// token (`Browser::waiting_sessions`).
    #[cfg(feature = "browser")]
    pub async fn waiting_sessions(&self) -> Result<Vec<crate::WaitingSession>> {
        self.owner().await?.browser().waiting_sessions().await
    }

    /// One session's open tabs, read with the owner token.
    #[cfg(feature = "browser")]
    pub async fn session_tabs(&self, session: &str) -> Result<Vec<crate::TabSummary>> {
        self.owner().await?.browser().session_tabs(session).await
    }

    /// What the browser and each session cost, with the owner token.
    #[cfg(feature = "browser")]
    pub async fn stats(&self) -> Result<crate::Stats> {
        self.owner().await?.browser().stats().await
    }

    /// Opens an owner connection for reading the retained session journals.
    pub async fn journal(&self) -> Result<Client> {
        self.owner().await
    }

    /// Starts ending session `id`, with the owner token.
    #[cfg(feature = "browser")]
    pub async fn end_session(&self, id: &str) -> Result<()> {
        self.owner().await?.browser().end_session(id).await
    }

    /// Deletes project space `id` (`Browser::delete_space`), with the owner
    /// token.
    #[cfg(feature = "browser")]
    pub async fn delete_space(&self, id: &str) -> Result<()> {
        self.owner().await?.browser().delete_space(id).await
    }

    /// Restores the ending session `id`, with the owner token.
    #[cfg(feature = "browser")]
    pub async fn cancel_end(&self, id: &str) -> Result<()> {
        self.owner().await?.browser().cancel_end(id).await
    }

    /// Watches `tab` in the headless session `session` live, on its own
    /// owner connection (`Watch::open`).
    #[cfg(feature = "browser")]
    pub async fn watch(&self, session: &str, tab: &crate::Tab) -> Result<crate::Watch> {
        crate::Watch::open(self.owner().await?, session, tab).await
    }

    /// An owner connection to drive watched tabs with (`Browser::drive`).
    /// Keep it while driving: the tab it drives goes back when it closes,
    /// so each drive call cannot open a connection of its own.
    pub async fn driver(&self) -> Result<Client> {
        self.owner().await
    }

    /// An owner connection for the person's side of the browser, such as
    /// letting a feature in ([`Client::browser`]).
    #[cfg(feature = "browser")]
    pub async fn for_person(&self) -> Result<Client> {
        self.owner().await
    }

    /// Revives the settled session `id`, with the owner token.
    #[cfg(feature = "browser")]
    pub async fn revive_session(&self, id: &str) -> Result<()> {
        self.owner().await?.browser().revive_session(id).await
    }

    async fn owner(&self) -> Result<Client> {
        let state_dir = self.state_dir.as_deref().ok_or_else(no_state_dir)?;
        let owner = owner_token(state_dir).await?;
        match Client::connect(&self.socket, &owner).await {
            Err(e) if !matches!(e, Error::Rejected(_)) => {
                Err(self.installed_service_problem().await.unwrap_or(e))
            }
            connected => connected,
        }
    }
}

pub(crate) async fn owner_token(state_dir: &Path) -> Result<String> {
    let path = state_dir.join("owner-token");
    tokio::fs::read_to_string(&path)
        .await
        .map(|t| t.trim().to_owned())
        .map_err(|e| {
            Error::Protocol(format!(
                "no workspace token (CLAST_BROWSER_TOKEN) and no owner token at {}: {e}; is clast-browserd running with --state-dir {}?",
                path.display(),
                state_dir.display()
            ))
        })
}

pub(crate) fn no_state_dir() -> Error {
    Error::Protocol(
        "set CLAST_BROWSER_STATE_DIR, or CLAST_BROWSER_SOCKET and CLAST_BROWSER_TOKEN".into(),
    )
}

fn default_state_dir() -> Option<PathBuf> {
    let var = |name| std::env::var_os(name).filter(|v| !v.is_empty());
    var("XDG_STATE_HOME")
        .map(|state| PathBuf::from(state).join("clast-browser"))
        .or_else(|| {
            // Not `HOME`, which only some Windows shells set: a client in
            // one of them would look for another service.
            if cfg!(windows) {
                var("LOCALAPPDATA").map(|dir| PathBuf::from(dir).join("clast-browser\\state"))
            } else {
                var("HOME").map(|home| PathBuf::from(home).join(".local/state/clast-browser"))
            }
        })
}

/// Where a harness names the session that started this process, in order:
/// T3 Code's thread, then Claude Code's session, then Codex's thread. Each
/// is inherited by the processes the harness starts (#926).
const SESSION_KEY_VARS: [&str; 3] = [
    "T3CODE_THREAD_ID",
    "CLAUDE_CODE_SESSION_ID",
    "CODEX_THREAD_ID",
];

/// The first harness session id `var` finds, hashed with its variable's
/// name so the service never sees the raw id and two harnesses' ids never
/// collide. `None` without one: the agent gets its own unlinked session.
/// The MCP server and `clast-browser notes watch` use it, so both find the
/// same session.
pub fn session_key(var: impl Fn(&str) -> Option<String>) -> Option<String> {
    SESSION_KEY_VARS.iter().find_map(|name| {
        let value = var(name).filter(|v| !v.is_empty())?;
        let mut hash = Sha256::new();
        hash.update(b"clast-browser session key v1\0");
        hash.update(name.as_bytes());
        hash.update(b"\0");
        hash.update(value.as_bytes());
        Some(hash.finalize().iter().map(|b| format!("{b:02x}")).collect())
    })
}

#[cfg(test)]
mod tests {
    use super::session_key;

    fn key(vars: &[(&str, &str)]) -> Option<String> {
        session_key(|name| {
            vars.iter()
                .find(|(n, _)| *n == name)
                .map(|(_, v)| (*v).to_owned())
        })
    }

    /// #926: the first harness id set names the session, hashed with its
    /// variable, so equal ids from two harnesses differ; empty is unset.
    #[test]
    fn the_session_key_comes_from_the_first_harness_id_set() {
        assert_eq!(key(&[]), None);
        assert_eq!(key(&[("T3CODE_THREAD_ID", "")]), None);
        let claude = key(&[("CLAUDE_CODE_SESSION_ID", "abc")]).unwrap();
        assert_eq!(claude.len(), 64);
        assert!(!claude.contains("abc"));
        assert_eq!(
            key(&[("T3CODE_THREAD_ID", ""), ("CLAUDE_CODE_SESSION_ID", "abc")]),
            Some(claude.clone())
        );
        let t3 = key(&[("T3CODE_THREAD_ID", "abc"), ("CLAUDE_CODE_SESSION_ID", "x")]);
        assert_ne!(t3, Some(claude.clone()), "T3 Code's thread comes first");
        assert_ne!(key(&[("CODEX_THREAD_ID", "abc")]), Some(claude));
    }
}
