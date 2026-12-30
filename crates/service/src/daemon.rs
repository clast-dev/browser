//! `clast-browser serve`: serves workspaces on a local socket and starts the
//! pinned Chromium on the first call that needs it.
//!
//! The socket answers `hello` as soon as the daemon starts; calls that need
//! no browser (sessions, settings, a new workspace's tabs and usage) never
//! start one. When Chromium is not installed, the first call that needs it
//! starts the download in the background, and calls that need it answer
//! `browser_installing` with the progress until it is done. A failed
//! download answers `browser_install_failed` with the reason once; the next
//! call downloads again.
//!
//! ```text
//! clast-browser serve --socket PATH --state-dir DIR [--chrome PATH] [--cache-dir DIR] [--window-size WxH[@SCALE]] [--freeze-after TIME] [--unload-idle-after TIME] [--max-loaded-tabs N] [--engine-sleep-after TIME] [--session-settle-after TIME] [--session-keep-settled TIME] [--scan-ports on|off] [--port-range START-END] [--service-exit-idle-after TIME] [--max-sessions N] [--max-memory BYTES]
//! clast-browser serve --install [--cache-dir DIR]
//! clast-browser serve --update MANIFEST-URL [--cache-dir DIR]
//! ```
//!
//! `--install` only downloads the current Chromium build and prints its path.
//! Settings also come from environment
//! variables or from `DIR/settings.toml` (see `README.md`). A flag
//! wins over the variable, the variable over the file, the file over the
//! default. A
//! bad value, or an unknown key in the file, refuses the start with
//! `config_invalid` naming it. `clast-browser config` reads and writes the
//! file.
//!
//! `--update` fetches a signed release manifest (signature at `URL.sig`) and
//! installs its build when it is newer; see `docs/chromium.md`. Starting
//! never fetches a manifest, and a build past its update window only warns.
//! `--window-size` sets the viewport of new Chromium tabs, and with `@SCALE`
//! its pixels per CSS pixel (default: the main screen's largest 16:9 area at
//! its density, or 1280x720 without a screen).
//! `--freeze-after` freezes a tab no call has used for that long (default
//! `60s`, `off` never): its page stops running timers, animation frames
//! and scripts but keeps its state, and its next call wakes it. A session
//! that is held, or runs a workflow, keeps its tabs awake. A frozen tab that
//! got input stays frozen; one that did not still unloads.
//! `--unload-idle-after` unloads a tab no call has used for that long
//! (`500ms`, `90s`, `10m`; default `10m`, `off` never); its next call
//! reloads it and says so. A tab that got input since its last navigation
//! is never unloaded by this timer.
//! `--max-loaded-tabs` caps each workspace's loaded tabs (default `off`:
//! no cap).
//! Opening or reloading a tab past it unloads the workspace's least recently
//! used idle tab first, and fails with `over_budget` when every loaded tab
//! is in use.
//! `--max-sessions` refuses a new session while that many run, and
//! `--max-memory` while the service and its browsers use that much (both
//! default `off`), or keeps it in line if it asks to wait. See
//! `admission.rs`.
//! `--engine-sleep-after` stops Chromium once no tab of any workspace has
//! been loaded for that long (default `2m`, `off` never) and no call is
//! running. A touched tab never unloads by `--unload-idle-after`, so it keeps
//! Chromium awake. The workspaces keep their tabs: each is listed with the
//! URL and title it had, under the same id, and its next call loads it again
//! and says so (`reloaded`). Each workspace keeps its cookies and the
//! localStorage of the sites its tabs visited, in memory only (#25). A
//! tab's console and network logs, refs and history are gone, and so are
//! sessionStorage, IndexedDB and Cache Storage. A crashed Chromium is
//! started again in fresh contexts: the workspaces keep their tokens but
//! lose their tabs, cookies and storage, and each hears of the crash once,
//! as a `browser_crashed` error.
//! `--session-settle-after` settles a session once no agent has been
//! connected for that long (default `60m`, `off` never), unless a person
//! controls one of its tabs or one is being recorded: its tabs unload, its
//! cookies and storage stay. `clast-browser sessions revive`, or an agent
//! connecting with its token, makes it active again.
//! `--session-keep-settled` ends a session the MCP server made for itself
//! (`mcp_auto`) once it has been settled that long (default `24h`, `1h` to
//! `30d`); explicit sessions end only by `clast-browser sessions end`. A
//! restart of the service ends every session but a project's own space,
//! which the next service lists again (`spaces.rs`).
//! Started by launchd or systemd with its socket (`clast-browser
//! install-service`, #933), it serves that socket and never unlinks it; see
//! `activation.rs`.
//! `--service-exit-idle-after` stops the daemon itself once it has had no
//! session and no connected client for that long (default `30m`, `off`
//! never). Settled sessions keep it running, settled own spaces do not. A client that finds no daemon
//! starts one again (`Endpoint::ensure_service`).
//!
//! The owner token is written to `DIR/owner-token` (mode 0600) before the
//! socket accepts connections. `CLAST_BROWSER_NO_SANDBOX=1` disables the
//! Chromium sandbox for containers that cannot provide it.
//! `CLAST_BROWSER_CDP_TIMEOUT_MS` bounds each browser call (default 30 s).
//! One daemon per state directory and socket; a second one exits.

use std::ffi::OsString;
use std::fs::TryLockError;
use std::io::Write as _;
use std::path::PathBuf;
use std::process::ExitCode;

use std::time::Duration;

use std::sync::Arc;

use crate::activation::{self, Inherited};
use crate::screen::{Viewport, headless_viewport};
use crate::{Config, Installer, Profile, Service, SessionBrowsers, SessionLimits};
use clast_browser_engine::{DynEngine, EngineError};
use clast_browser_engine_chromium::{
    CALL_TIMEOUT, CAPABILITIES, Chromium, HeldChrome, LaunchOptions, NAME, UpdateOutcome,
    default_cache_dir, hold_chrome, hold_chrome_at, hold_chrome_reporting, process_memory,
    update_chrome,
};
use clast_browser_os::files::{self, Private as _};
use clast_browser_os::local;
use clast_browser_protocol::settings::{self, Key, Parsed, Setting, Source};

/// `clast-browser firefox-host`, which the service starts for each Firefox
/// workspace: the host of that workspace, on the pinned Firefox. Not for
/// people; the host token arrives on stdin.
pub fn firefox_host(args: impl IntoIterator<Item = OsString>) -> ExitCode {
    let usage = "usage: clast-browser firefox-host --socket PATH --cache-dir DIR \
                 [--profile-tag TAG] [--freeze-after MILLISECONDS]";
    let (mut socket, mut cache_dir, mut tag, mut freeze_after) = (None, None, None, None);
    let mut args = args.into_iter();
    while let Some(flag) = args.next() {
        let slot = match flag.to_str() {
            Some("--socket") => &mut socket,
            Some("--cache-dir") => &mut cache_dir,
            Some("--profile-tag") => &mut tag,
            Some("--freeze-after") => &mut freeze_after,
            _ => {
                eprintln!("unknown argument {flag:?}\n{usage}");
                return ExitCode::from(2);
            }
        };
        *slot = args.next().map(PathBuf::from);
    }
    let (Some(socket), Some(cache_dir)) = (socket, cache_dir) else {
        eprintln!("{usage}");
        return ExitCode::from(2);
    };
    // A service that ran on while its program was replaced gives none.
    let tag = tag.as_deref().and_then(|tag| tag.to_str());
    let freeze_after = freeze_after
        .and_then(|ms| ms.to_str()?.parse().ok())
        .map(Duration::from_millis);
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("clast-browser firefox-host: runtime: {e}");
            return ExitCode::FAILURE;
        }
    };
    let result = runtime.block_on(crate::firefox_host::run(
        &socket,
        cache_dir,
        tag.unwrap_or_default(),
        freeze_after,
    ));
    runtime.shutdown_background();
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("clast-browser firefox-host: {e}");
            ExitCode::FAILURE
        }
    }
}

enum Mode {
    Install { cache_dir: PathBuf },
    Update { cache_dir: PathBuf, url: String },
    Serve(Box<Args>),
}

struct Args {
    socket: PathBuf,
    state_dir: PathBuf,
    chrome: Option<PathBuf>,
    cache_dir: PathBuf,
    window_size: Option<Viewport>,
    settings: Settings,
}

/// The service's worker thread stack. Debug builds give every awaited future
/// its own slot in its caller's poll frame, so a request reserves about
/// 2 MiB (#560) and overflowed the default 2 MiB on Windows, where `cargo
/// run`'s `RUST_MIN_STACK` (#562) does not reach a service a client started
/// detached. Release builds reuse the slots and keep the default.
const WORKER_STACK: usize = if cfg!(debug_assertions) {
    8 << 20
} else {
    2 << 20
};

pub const USAGE: &str = "usage: clast-browser serve --socket PATH --state-dir DIR [--chrome PATH] [--cache-dir DIR] [--window-size WxH[@SCALE]] [--freeze-after TIME] [--unload-idle-after TIME] [--max-loaded-tabs N] [--engine-sleep-after TIME] [--session-settle-after TIME] [--session-keep-settled TIME] [--scan-ports on|off] [--port-range START-END] [--service-exit-idle-after TIME] [--journal-record all|off] [--journal-retention TIME] [--journal-max-size BYTES] [--journal-full-urls on|off] [--auto-allow-join on|off] [--max-sessions N] [--max-memory BYTES]
       clast-browser serve --install [--cache-dir DIR]
       clast-browser serve --update MANIFEST-URL [--cache-dir DIR]";

/// The settings: each from its flag, else its variable, else
/// `settings.toml` in the state directory, else its default. A bad value
/// anywhere refuses the start with `config_invalid`, naming it.
struct Settings {
    freeze_after: Option<Duration>,
    unload_idle_after: Option<Duration>,
    max_loaded_tabs: Option<usize>,
    engine_sleep_after: Option<Duration>,
    settle_sessions_after: Option<Duration>,
    keep_settled: Duration,
    service_exit_idle_after: Option<Duration>,
    limits: SessionLimits,
    report: Vec<Setting>,
}

fn resolve_settings(
    state_dir: &std::path::Path,
    flags: [Option<String>; Key::ALL.len()],
) -> Result<Settings, String> {
    let file = settings::File::read(state_dir).map_err(|e| e.to_string())?;
    let mut out = Settings {
        freeze_after: None,
        unload_idle_after: None,
        max_loaded_tabs: None,
        engine_sleep_after: None,
        settle_sessions_after: None,
        keep_settled: Duration::ZERO,
        service_exit_idle_after: None,
        limits: SessionLimits::default(),
        report: Vec::new(),
    };
    for (key, flag) in Key::ALL.into_iter().zip(flags) {
        // The history reads the file's values from the start (#97); the
        // other keys with no variable are read live where they are used
        // and by config queries.
        let history = matches!(key, Key::HistoryRecordAgents | Key::HistoryRetention);
        if key.env().is_none() && !history {
            continue;
        }
        let env = key
            .env()
            .and_then(|name| std::env::var(name).ok())
            .filter(|v| !v.is_empty());
        let (setting, parsed) = settings::resolve(key, flag.as_deref(), env.as_deref(), &file)
            .map_err(|e| e.to_string())?;
        match (key, parsed) {
            (Key::FreezeAfter, Parsed::Time(t)) => out.freeze_after = t,
            (Key::UnloadIdleAfter, Parsed::Time(t)) => out.unload_idle_after = t,
            (Key::EngineSleepAfter, Parsed::Time(t)) => out.engine_sleep_after = t,
            (Key::MaxLoaded, Parsed::Count(n)) => out.max_loaded_tabs = n,
            (Key::SettleAfter, Parsed::Time(t)) => out.settle_sessions_after = t,
            (Key::KeepSettled, Parsed::Time(Some(t))) => out.keep_settled = t,
            (Key::ServiceExitIdleAfter, Parsed::Time(t)) => out.service_exit_idle_after = t,
            (Key::MaxSessions, Parsed::Count(n)) => out.limits.max_sessions = n,
            (Key::MaxMemory, Parsed::Memory(max)) => {
                if max.is_some() && process_memory(std::process::id()).is_none() {
                    let given = match setting.source {
                        Source::Flag => key.flag(),
                        Source::Env => key.env(),
                        Source::File | Source::Default => None,
                    };
                    return Err(format!(
                        "config_invalid: {}: this system does not report how much memory a process uses; use off",
                        given.unwrap_or(key.name())
                    ));
                }
                out.limits.max_memory = max;
            }
            // The service uses these directly from the effective settings.
            (
                Key::ScanPorts | Key::JournalRecord | Key::JournalFullUrls | Key::AutoAllowJoin,
                Parsed::Switch(_),
            )
            | (Key::PortRange, Parsed::Text)
            | (Key::JournalRetention, Parsed::Time(Some(_)))
            | (Key::JournalMaxSize, Parsed::Bytes(_))
            | (Key::HistoryRecordAgents, Parsed::Switch(_))
            | (Key::HistoryRetention, Parsed::Time(_)) => {}
            _ => unreachable!("each key parses to its own kind"),
        }
        out.report.push(setting);
    }
    Ok(out)
}

/// `1280x720`, or `1280x720@2` for 2 pixels per CSS pixel.
fn parse_size(s: &std::ffi::OsStr) -> Result<Viewport, String> {
    let text = s.to_string_lossy();
    let (size, scale) = text.split_once('@').unwrap_or((&text, "1"));
    size.split_once('x')
        .and_then(|(w, h)| {
            Some(Viewport {
                size: (w.parse().ok()?, h.parse().ok()?),
                scale: scale.parse().ok()?,
            })
        })
        .filter(|v| v.size.0 > 0 && v.size.1 > 0 && (1.0..=4.0).contains(&v.scale))
        .ok_or_else(|| format!("--window-size wants WxH or WxH@SCALE (1 to 4), got {text}"))
}

fn parse_args(args: impl IntoIterator<Item = OsString>) -> Result<Mode, String> {
    let mut install = false;
    let mut socket = None;
    let mut state_dir = None;
    let mut chrome = None;
    let mut cache_dir = None;
    let mut window_size = None;
    let mut flags: [Option<String>; Key::ALL.len()] = Default::default();
    let mut update = None;
    let mut args = args.into_iter();
    while let Some(flag) = args.next() {
        if let Some(i) = Key::ALL
            .iter()
            .position(|key| key.flag().is_some_and(|f| flag == f))
        {
            let value = args
                .next()
                .ok_or_else(|| format!("{flag:?} needs a value"))?;
            flags[i] = Some(value.to_string_lossy().into_owned());
            continue;
        }
        let slot = match flag.to_str() {
            Some("--socket") => &mut socket,
            Some("--state-dir") => &mut state_dir,
            Some("--chrome") => &mut chrome,
            Some("--cache-dir") => &mut cache_dir,
            Some("--window-size") => &mut window_size,
            Some("--update") => &mut update,
            Some("--install") => {
                install = true;
                continue;
            }
            Some("-h" | "--help") => return Err(USAGE.into()),
            _ => return Err(format!("unknown argument {flag:?}\n{USAGE}")),
        };
        *slot = Some(PathBuf::from(
            args.next()
                .ok_or_else(|| format!("{flag:?} needs a value"))?,
        ));
    }
    let cache_dir = cache_dir.unwrap_or_else(default_cache_dir);
    if install && update.is_some() {
        return Err(format!(
            "--install and --update are separate modes\n{USAGE}"
        ));
    }
    if install {
        return Ok(Mode::Install { cache_dir });
    }
    if let Some(url) = update {
        let url = url
            .into_os_string()
            .into_string()
            .map_err(|url| format!("--update wants a URL, got {url:?}"))?;
        return Ok(Mode::Update { cache_dir, url });
    }
    let socket = socket.ok_or(USAGE)?;
    let state_dir = state_dir.ok_or(USAGE)?;
    let window_size = window_size.map(|s| parse_size(s.as_os_str())).transpose()?;
    let settings = resolve_settings(&state_dir, flags)?;
    Ok(Mode::Serve(Box::new(Args {
        socket,
        state_dir,
        chrome,
        cache_dir,
        window_size,
        settings,
    })))
}

/// Runs the service with `args`, the arguments after `clast-browser serve`.
///
/// # Safety
///
/// Call it before the process starts any thread: it removes systemd's
/// socket variables from the environment (`activation.rs`), and reads the
/// main screen ([`headless_viewport`]).
pub unsafe fn main(args: impl IntoIterator<Item = OsString>) -> ExitCode {
    // SAFETY: no thread runs yet, as this function's contract requires.
    let inherited = match unsafe { activation::take() } {
        Ok(inherited) => inherited,
        Err(e) => {
            eprintln!("clast-browserd: inherited socket: {e}");
            return ExitCode::FAILURE;
        }
    };
    let mut mode = parse_args(args);
    if let Ok(Mode::Serve(args)) = &mut mode {
        args.window_size.get_or_insert_with(headless_viewport);
    }
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_stack_size(WORKER_STACK)
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("clast-browserd: runtime: {e}");
            return ExitCode::FAILURE;
        }
    };
    let code = runtime.block_on(start(mode, inherited));
    // A browser download still running on a blocking thread must not keep
    // a stopped daemon alive; Chromium itself was stopped before this.
    runtime.shutdown_background();
    code
}

async fn start(mode: Result<Mode, String>, inherited: Option<Inherited>) -> ExitCode {
    let result = match mode {
        Ok(Mode::Install { cache_dir }) => install(cache_dir)
            .await
            .and_then(|held| print_line(&held.exe.display().to_string())),
        Ok(Mode::Update { cache_dir, url }) => update(cache_dir, url).await.and_then(|outcome| {
            print_line(&match outcome {
                UpdateOutcome::Updated { version, exe } => {
                    format!(
                        "installed chrome-headless-shell {version}: {}",
                        exe.display()
                    )
                }
                UpdateOutcome::UpToDate { version } => {
                    format!("chrome-headless-shell {version} is current")
                }
            })
        }),
        Ok(Mode::Serve(args)) => run(*args, inherited).await,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("clast-browserd: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Prints the one line of a command. A reader that closed the pipe, as
/// `grep -q` does, is no failure.
fn print_line(line: &str) -> Result<(), String> {
    match writeln!(std::io::stdout(), "{line}") {
        Err(e) if e.kind() != std::io::ErrorKind::BrokenPipe => {
            Err(format!("writing the output failed: {e}"))
        }
        _ => Ok(()),
    }
}

async fn install(cache_dir: PathBuf) -> Result<HeldChrome, String> {
    tokio::task::spawn_blocking(move || hold_chrome(&cache_dir))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("chrome-headless-shell: {e}"))
}

async fn update(cache_dir: PathBuf, url: String) -> Result<UpdateOutcome, String> {
    tokio::task::spawn_blocking(move || update_chrome(&cache_dir, &url))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("update: {e}"))
}

/// Takes an exclusive lock on `path` (created 0600) for as long as the
/// returned file lives, or fails at once if another process holds it.
fn exclusive_lock(path: &std::path::Path, held_by: &str) -> Result<std::fs::File, String> {
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .private()
        .open(path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => {
            Err(format!("another clast-browserd is running {held_by}"))
        }
        Err(TryLockError::Error(e)) => Err(format!("{}: {e}", path.display())),
    }
}

/// The locks a daemon holds for its whole life, taken before it launches
/// Chromium or touches the owner token or socket:
/// - `<state-dir>/lock`: one daemon per state directory;
/// - `<socket>.lock`: one daemon per socket path, so two daemons with
///   different state directories cannot both probe a free path, then unlink
///   and bind over each other.
fn lock_instance(
    state_dir: &std::path::Path,
    socket: &std::path::Path,
) -> Result<[std::fs::File; 2], String> {
    files::create_private_dir(state_dir).map_err(|e| format!("state dir: {e}"))?;
    let state = exclusive_lock(
        &state_dir.join("lock"),
        &format!("with state dir {}", state_dir.display()),
    )?;
    let mut socket_lock = socket.as_os_str().to_owned();
    socket_lock.push(".lock");
    let socket = exclusive_lock(
        std::path::Path::new(&socket_lock),
        &format!("on socket {}", socket.display()),
    )?;
    Ok([state, socket])
}

async fn run(args: Args, inherited: Option<Inherited>) -> Result<(), String> {
    // An inherited socket's own address is no check: launchd binds it at a
    // temporary path and renames it to the plist's.
    let _locks = lock_instance(&args.state_dir, &args.socket)?;
    // A socket that answers belongs to a live process that does not take
    // the lock (not a clast-browserd); only a dead daemon's file may go.
    // The service manager's socket answers for this daemon.
    if inherited.is_none() && local::answers(&args.socket) {
        return Err(format!(
            "{} is in use by another process",
            args.socket.display()
        ));
    }
    // The build is held for the whole run once installed: relaunches reuse
    // it, so `--update` must not prune it while the daemon lives. Nothing
    // is downloaded or launched until a call needs the browser.
    let installer = Arc::new(match args.chrome {
        // Also the path `--install` printed, which lives in the cache.
        Some(path) => Installer::ready(
            hold_chrome_at(&args.cache_dir, &path)
                .map_err(|e| format!("{}: {e}", path.display()))?,
        ),
        None => {
            let cache_dir = args.cache_dir.clone();
            Installer::new(move |progress| {
                hold_chrome_reporting(&cache_dir, progress)
                    .map_err(|e| std::io::Error::other(format!("chrome-headless-shell: {e}")))
            })
        }
    });
    let opts = LaunchOptions {
        no_sandbox: std::env::var_os("CLAST_BROWSER_NO_SANDBOX").is_some_and(|v| v == "1"),
        call_timeout: std::env::var("CLAST_BROWSER_CDP_TIMEOUT_MS")
            .ok()
            .and_then(|ms| ms.parse().ok())
            .map_or(CALL_TIMEOUT, Duration::from_millis),
        window_size: args.window_size.map(|viewport| viewport.size),
        scale: args.window_size.map(|viewport| viewport.scale),
        isolate_sites: false,
        profile: None,
        holds: None,
        adopt_popups: true,
    };
    // Each session's Chromium keeps its site data in a profile of its own
    // (#48). Profiles left by a daemon that did not end its browsers go
    // first, under the state directory's lock.
    let all_profiles = args.state_dir.join("chromium-profiles");
    match remove_profiles(&all_profiles) {
        // A scanner or a dying browser may still hold a file. This run's
        // profiles are in a directory of their own, and its end or the next
        // start tries again.
        Err(e) if cfg!(windows) => eprintln!("clast-browserd: {e}"),
        removed => removed?,
    }
    let profiles = all_profiles.join(&crate::random_hex()[..8]);
    let launch_profiles = profiles.clone();
    // Not among those: it stays when its session and this daemon end.
    let person_profile = args.state_dir.join("your-tabs");
    let launch = move |profile: Profile<'_>| {
        let (installer, mut opts) = (installer.clone(), opts.clone());
        let profile = match profile {
            Profile::Session(session) => launch_profiles.join(session),
            Profile::Person => person_profile.clone(),
        };
        let persons = profile == person_profile;
        Box::pin(async move {
            let held = installer.get().await?;
            if persons {
                let lock = profile_lock(&profile.with_extension("lock")).await?;
                opts.holds = Some(Arc::new(lock));
            }
            private_dir(&profile).map_err(|e| at(&profile, &e))?;
            opts.profile = Some(profile);
            let engine = Chromium::launch(&held.exe, &opts).await?;
            eprintln!("clast-browserd: started chromium (pid {})", engine.pid());
            Ok(DynEngine::new(engine))
        }) as _
    };
    let remove_profiles_of = profiles.clone();
    let remove = move |session: &str| {
        let profile = remove_profiles_of.join(session);
        Box::pin(async move {
            let removed = tokio::task::spawn_blocking(move || remove_profiles(&profile)).await;
            let removed = removed.unwrap_or_else(|e| Err(e.to_string()));
            if let Err(e) = &removed {
                eprintln!("clast-browserd: {e}");
            }
            removed
        }) as _
    };
    let config = Config {
        files_dir: args.state_dir.clone(),
        max_loaded_tabs: args.settings.max_loaded_tabs,
        relaunch: None,
        settings: args.settings.report,
    };
    let (service, owner_token) = Service::unstarted(NAME, CAPABILITIES, config);
    service.set_session_browsers(SessionBrowsers {
        launch: Box::new(launch),
        remove: Box::new(remove),
    });
    service.set_session_limits(args.settings.limits);
    // Firefox workspaces run their host as this same binary.
    if let Ok(exe) = std::env::current_exe() {
        // WebKit workspaces go to the Mac app beside this binary
        // (`Contents/MacOS` in the bundle).
        let app = exe.with_file_name("clast-browser-shell");
        if cfg!(target_os = "macos") {
            service.set_webkit_host(app, args.socket.clone(), Some(args.state_dir.clone()));
        } else {
            service.set_app_socket(args.socket.clone(), Some(args.state_dir.clone()));
        }
        service.set_firefox_host(
            exe,
            args.socket.clone(),
            args.cache_dir.clone(),
            args.settings.freeze_after,
        );
        service.restore_spaces().await;
    }
    // Read now: an update may replace the file while this daemon runs.
    if let Some(build) = std::env::current_exe()
        .ok()
        .and_then(|exe| clast_browser_protocol::exe_build(&exe))
    {
        service.set_build(build);
    }

    let token_path = args.state_dir.join("owner-token");
    let _ = std::fs::remove_file(&token_path);
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .private()
        .open(&token_path)
        .and_then(|mut f| {
            files::check_private(&f)?;
            std::io::Write::write_all(&mut f, owner_token.as_bytes())
        })
        .map_err(|e| format!("owner token: {e}"))?;

    let listener = match inherited {
        // The manager owns the file: never unlink or rebind it, so it keeps
        // starting the service after this one exits.
        Some(listener) => {
            eprintln!(
                "clast-browserd: listening on {} (from the service manager)",
                args.socket.display()
            );
            activation::serve(listener).map_err(|e| e.to_string())?
        }
        None => {
            let listener = local::listen(&args.socket)
                .map_err(|e| format!("bind {}: {e}", args.socket.display()))?;
            eprintln!("clast-browserd: listening on {}", args.socket.display());
            listener
        }
    };

    // Returning drops the engine, which stops Chromium and removes its
    // temporary profile; SIGKILL leaves the profile behind.
    let terminated = terminated().map_err(|e| format!("signal handler: {e}"))?;
    let freezing = async {
        match args.settings.freeze_after {
            Some(idle) => service.clone().freeze_idle_tabs(idle).await,
            None => std::future::pending().await,
        }
    };
    let unloading = async {
        match args.settings.unload_idle_after {
            Some(idle) => service.clone().unload_idle_tabs(idle).await,
            None => std::future::pending().await,
        }
    };
    let exiting = async {
        match args.settings.engine_sleep_after {
            Some(idle) => service.clone().sleep_idle_browser(idle).await,
            None => std::future::pending().await,
        }
    };
    let settling = async {
        let keep = args.settings.keep_settled;
        match args.settings.settle_sessions_after {
            Some(after) => service.clone().settle_sessions(after, keep).await,
            None => std::future::pending().await,
        }
    };
    let leaving = async {
        match args.settings.service_exit_idle_after {
            Some(idle) => service.clone().exit_when_unused(idle).await,
            None => std::future::pending().await,
        }
    };
    let result = tokio::select! {
        r = service.clone().serve(listener) => r.map_err(|e| e.to_string()),
        () = leaving => {
            eprintln!("clast-browserd: no session or client, exiting");
            Ok(())
        }
        () = service.stop_requested() => {
            eprintln!("clast-browserd: stopped by a client of another build");
            Ok(())
        }
        () = freezing => Ok(()),
        () = unloading => Ok(()),
        () = exiting => Ok(()),
        () = settling => Ok(()),
        () = service.clone().delete_old_sign_ins() => Ok(()),
        _ = tokio::signal::ctrl_c() => Ok(()),
        () = terminated => Ok(()),
    };
    service.save_spaces().await;
    service.flush_journal().await;
    // The sessions end with the daemon, and their logins leave the disk.
    service.close_browsers().await;
    if let Err(e) = remove_profiles(&all_profiles) {
        eprintln!("clast-browserd: {e}");
    }
    result
}

/// Resolves on SIGTERM. Windows sends a process without a console no such
/// signal; clients stop the service over its socket.
#[cfg(unix)]
pub(crate) fn terminated() -> std::io::Result<impl Future<Output = ()>> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut term = signal(SignalKind::terminate())?;
    Ok(async move {
        term.recv().await;
    })
}

#[cfg(windows)]
pub(crate) fn terminated() -> std::io::Result<impl Future<Output = ()>> {
    Ok(std::future::pending())
}

/// How long a browser may still use the profile of the person's tabs: longer
/// than one gets to close its tabs and itself. One whose service was killed
/// ends by itself, usually at once.
const PROFILE_FREE_WITHIN: Duration = Duration::from_secs(20);

/// The lock file `path`, once no browser that [holds](LaunchOptions::holds)
/// it is left.
async fn profile_lock(path: &std::path::Path) -> Result<std::fs::File, EngineError> {
    let deadline = tokio::time::Instant::now() + PROFILE_FREE_WITHIN;
    loop {
        if let Some(file) = files::open_alone(path).map_err(|e| at(path, &e))? {
            return Ok(file);
        }
        if tokio::time::Instant::now() >= deadline {
            let why = "the browser of your last tabs is still closing; try again";
            return Err(EngineError::Engine(why.into()));
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn at(path: &std::path::Path, e: &std::io::Error) -> EngineError {
    EngineError::Engine(format!("{}: {e}", path.display()))
}

/// Makes `dir`, or checks that only this user can open the one there is.
fn private_dir(dir: &std::path::Path) -> std::io::Result<()> {
    files::create_private_dir(dir)?;
    match files::is_private_dir(dir)? {
        true => Ok(()),
        false => Err(std::io::Error::other("another account can open it")),
    }
}

/// How long the helper processes of a browser that is gone get to stop
/// writing to its profile.
const PROFILE_WRITERS_GONE: Duration = Duration::from_secs(2);

/// Deletes every session's Chromium profile; no browser of this state
/// directory may run.
fn remove_profiles(dir: &std::path::Path) -> Result<(), String> {
    use std::io::ErrorKind::{DirectoryNotEmpty, NotFound};
    // Windows refuses to delete a file that is still open.
    let in_use = |e: &std::io::Error| cfg!(windows) || e.kind() == DirectoryNotEmpty;
    let deadline = std::time::Instant::now() + PROFILE_WRITERS_GONE;
    loop {
        match std::fs::remove_dir_all(dir) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == NotFound => return Ok(()),
            Err(e) if in_use(&e) && std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => return Err(format!("removing {}: {e}", dir.display())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A killed Chromium's helper processes can outlive it for a moment and
    /// still write to the profile.
    #[test]
    fn a_profile_still_being_written_to_is_removed() {
        let state = tempfile::tempdir().unwrap();
        let profile = state.path().join("w1");
        std::fs::create_dir(&profile).unwrap();
        let writers: Vec<_> = (0..4)
            .map(|writer| {
                let profile = profile.clone();
                std::thread::spawn(move || {
                    let until = std::time::Instant::now() + Duration::from_millis(300);
                    let mut file = 0;
                    while std::time::Instant::now() < until
                        && std::fs::write(profile.join(format!("{writer}-{file}")), "x").is_ok()
                    {
                        file += 1;
                    }
                })
            })
            .collect();
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(remove_profiles(&profile), Ok(()));
        for writer in writers {
            writer.join().unwrap();
        }
        assert!(!profile.exists());
    }

    #[test]
    fn a_window_size_takes_an_optional_scale() {
        let parsed = |text: &str| parse_size(text.as_ref()).ok();
        let at = |size, scale| Some(Viewport { size, scale });
        assert_eq!(parsed("1280x720"), at((1280, 720), 1.0));
        assert_eq!(parsed("1280x720@2"), at((1280, 720), 2.0));
        for bad in ["1280", "0x720", "1280x720@", "1280x720@0", "1280x720@NaN"] {
            assert_eq!(parsed(bad), None, "{bad}");
        }
    }

    /// #691: a flag wins over the file, and a limit that the system cannot
    /// check names what set it.
    #[test]
    fn session_limits_come_from_the_file_and_its_flags() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(settings::FILE_NAME);
        std::fs::write(&file, "[sessions]\nmax_active = 2\n").unwrap();
        let limits = |flags| resolve_settings(dir.path(), flags).map(|s| s.limits);
        assert_eq!(limits(Default::default()).unwrap().max_sessions, Some(2));
        let mut flags: [Option<String>; Key::ALL.len()] = Default::default();
        let at = |key| Key::ALL.iter().position(|&k| k == key).unwrap();
        flags[at(Key::MaxSessions)] = Some("off".into());
        assert_eq!(limits(flags.clone()).unwrap().max_sessions, None);

        std::fs::write(&file, "[sessions]\nmax_memory = '4GiB'\n").unwrap();
        let read = limits(Default::default()).map(|l| l.max_memory);
        if process_memory(std::process::id()).is_some() {
            assert_eq!(read, Ok(Some(4 << 30)));
        } else {
            let error = read.unwrap_err();
            assert!(
                error.starts_with("config_invalid: sessions.max_memory: "),
                "{error}"
            );
        }
        flags[at(Key::MaxMemory)] = Some("off".into());
        assert_eq!(limits(flags).unwrap().max_memory, None);
    }

    /// No file keeps the behavior from before the file existed.
    #[test]
    fn no_file_and_no_flags_keep_the_old_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let tabs = resolve_settings(dir.path(), Default::default()).unwrap();
        assert_eq!(tabs.freeze_after, Some(Duration::from_secs(60)));
        assert_eq!(tabs.unload_idle_after, Some(Duration::from_secs(600)));
        assert_eq!(tabs.engine_sleep_after, Some(Duration::from_secs(120)));
        assert_eq!(tabs.max_loaded_tabs, None);
        assert_eq!(tabs.settle_sessions_after, Some(Duration::from_secs(3600)));
        assert_eq!(tabs.keep_settled, Duration::from_secs(24 * 3600));
        assert_eq!(
            tabs.service_exit_idle_after,
            Some(Duration::from_secs(1800))
        );
        assert!(
            tabs.report
                .iter()
                .all(|s| s.source == settings::Source::Default)
        );
    }

    #[test]
    fn flags_win_over_the_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            settings::path(dir.path()),
            "[tabs]\nmax_loaded = 2\nengine_sleep_after = \"off\"\n",
        )
        .unwrap();
        let mut flags: [Option<String>; Key::ALL.len()] = Default::default();
        let max_loaded = Key::ALL.iter().position(|k| *k == Key::MaxLoaded).unwrap();
        flags[max_loaded] = Some("5".into());
        let tabs = resolve_settings(dir.path(), flags).unwrap();
        assert_eq!(tabs.max_loaded_tabs, Some(5));
        assert_eq!(tabs.engine_sleep_after, None);
        let sources: Vec<_> = tabs.report.iter().map(|s| s.source.as_str()).collect();
        assert_eq!(
            sources,
            [
                "default", "default", "file", "flag", "default", "default", "default", "default",
                "default", "default", "default", "default", "default", "default", "default",
                "default", "default", "default"
            ]
        );
    }

    /// The history takes its settings from the report at start (#97).
    #[test]
    fn the_history_settings_reach_the_report() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            settings::path(dir.path()),
            "[history]\nrecord_agents = \"on\"\n",
        )
        .unwrap();
        let tabs = resolve_settings(dir.path(), Default::default()).unwrap();
        let agents = tabs
            .report
            .iter()
            .find(|s| s.key == "history.record_agents")
            .unwrap();
        assert_eq!(
            (agents.value.as_str(), agents.source.as_str()),
            ("on", "file")
        );
    }
}
