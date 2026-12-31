//! `clast-browser`: the one command for the clast browser (#928). It runs
//! the service, the MCP server, and the MCP adapter's verbs for a shell,
//! over the SDK.
//!
//! ```text
//! clast-browser serve --socket PATH --state-dir DIR [...]  # the service; see clast_browser_service::daemon
//! clast-browser mcp [--unattended] [--mode visible|own-space | --engine auto|chromium|webkit|firefox]  # MCP on stdio
//! clast-browser --version                # the build id, as the app bundle's script set it
//! clast-browser COMMAND --help           # or -h: the usage, with no service or window involved
//! eval "$(clast-browser workspace)"      # export CLAST_BROWSER_TOKEN=...
//! clast-browser workspace --show-revealed-passwords  # test accounts only
//! eval "$(clast-browser workspace --unattended)"  # a private test workspace, never a prompt
//! clast-browser claim [CODE]            # export line for a tab shared with Copy for Agent; CODE or stdin.
//!     # Notes the person left on the tab go to stderr
//! clast-browser open [URL]               # prints the tab id
//! clast-browser viewport TAB PRESET|WIDTHxHEIGHT[@RATIO]|reset  # one tab's CSS size and ratio
//! clast-browser request-rules TAB        # the tab's rules, in the order they are tried
//! clast-browser request-rules TAB add '{"url":"*/api","action":{"mock":{"status":503}}}'  # or - for stdin
//! clast-browser request-rules TAB remove ID | clear
//! clast-browser viewport-presets         # name, kind, WIDTHxHEIGHT@RATIO
//! clast-browser media TAB [--color-scheme dark|light|default] [--reduced-motion reduce|no-preference|default]
//! clast-browser certificate-hosts        # local hosts whose self-signed certificates are accepted
//! clast-browser certificate-hosts add HOST | remove HOST | clear
//! clast-browser test-setup TAB           # what waits for the tab's next page
//! clast-browser test-setup TAB add '{"script":{"source":"window.ready = true"}}'  # or - for stdin
//! clast-browser test-setup TAB add '{"timezone":"Europe/Berlin"}'   # also language, location
//! clast-browser test-setup TAB remove ID | clear
//! clast-browser test-sign-in save ORIGIN...  # keeps a test sign-in for another
//!     # private test workspace; prints its id, all it takes to restore it
//! clast-browser test-sign-in restore ID  # before the new workspace opens a tab
//! clast-browser test-sign-in delete ID  # - for either ID reads it from stdin,
//!     # out of the process list
//! clast-browser device TAB [PRESET] [--touch on|default] [--user-agent mobile|default]  # touch input, a phone's user agent
//! clast-browser emulate-network TAB online|offline      # only in a private test workspace
//! clast-browser emulate-network TAB slow [--latency-ms N] [--download-kbps N] [--upload-kbps N]
//! clast-browser navigate TAB URL
//! clast-browser snapshot TAB [--ref REF | --selector CSS] [--depth N] [--interactive] [--max N]
//!     [--since start|BASELINE]           # only what changed since an earlier one
//! clast-browser inspect TAB REF | --selector CSS [--depth N] [--max-bytes N]
//! clast-browser accessibility TAB [--json]
//!     # the element's HTML and the selectors that find it
//! clast-browser click TAB REF
//! clast-browser type TAB REF TEXT
//! clast-browser press TAB [REF] KEY      # Enter, Mod+A, Shift+Tab
//! clast-browser fill TAB REF TEXT        # prints the field's new value
//! clast-browser select-option TAB REF OPTION  # by value or label; prints the value
//! clast-browser paste TAB [REF] TEXT     # never uses the system clipboard
//! clast-browser upload TAB REF FILE...   # this process reads the files and sends them
//! clast-browser pointer TAB REF GESTURE [--border] [--frac] [--observation ID]
//!     # GESTURE: {"kind":"drag","path":[[0.1,0.1],[0.5,0.5]]}; prints the input path
//! clast-browser answer-dialog TAB accept|dismiss [TEXT]  # a prompt's answer
//! clast-browser screenshot TAB FILE [--ref REF | --full-page]  # writes a PNG; for an
//!     # element, prints its observation, scale and content box
//! clast-browser trace TAB start|stop    # Chromium performance trace
//! clast-browser record TAB start|stop   # Chromium video
//! clast-browser compare-screenshots BEFORE AFTER [--diff FILE]  # local PNGs
//! clast-browser network TAB [--url TEXT] [--failed] [--since POINT] [--type TYPE] [--method METHOD]
//!     # one line per request, its id first, then a cursor. POINT is such a
//!     # cursor or a change's --action ID: only what came after it; Chromium only
//! clast-browser network-messages TAB ID [--since POINT] [--limit N] [--max-bytes N]
//!     # the newest messages of a WebSocket or event stream; Chromium only.
//!     # Give it the POINT that network got, not the cursor network printed
//! clast-browser request TAB ID [--max-bytes N]  # what a request sent and
//!     # got back, with credentials as [redacted]; Chromium only
//! clast-browser scripts TAB [--search TEXT] [--script ID] [--line N [--column N]]
//!     [--max-bytes N] [--limit N]  # the page's scripts, places that match, or
//!     # one's source, with credentials as [redacted]; Chromium only
//! clast-browser run-page-script TAB SOURCE [--timeout-ms N]  # or - for stdin; private test Chromium only
//! clast-browser site-brief TAB [--json FILE]
//! clast-browser tabs
//! clast-browser downloads             # what became of each, and its path if
//!     # the app that saved it shares that
//! clast-browser close TAB
//! clast-browser request-human TAB login|captcha|confirm|other [DETAIL]  # prints the request id
//! clast-browser request-human TAB --resolved  # ends the tab's request
//! clast-browser request-site-signin SITE  # copies the person's sign-in to
//!     # SITE (example.com) from the Clast Browser app, once they allow it
//! clast-browser fill-login TAB REF  # fills the person's saved login into a
//!     # password field, or only its username into a username or email field
//!     # (run it on each page of an identifier-first sign-in: the login the
//!     # person picked on the first is used on the second); only for a
//!     # profile window joined by approval, and the password never reaches
//!     # this process (a username fill prints the username)
//! clast-browser receipt ID             # what became of a change sent with --action ID
//! clast-browser config list              # each setting, its value and its source
//! clast-browser config get KEY           # tabs.max_loaded
//! clast-browser config set KEY VALUE     # writes settings.toml
//! clast-browser bridge [--silence-limit SECONDS] [--newest-picture]
//!     # carries one connection to this machine's service over standard input
//!     # and output, as its owner: what a client on another machine starts
//!     # through ssh, not for typing.
//!     # With the limit, hearing nothing from there for that long ends it.
//!     # With --newest-picture, pictures wait until the client got earlier ones
//! clast-browser install-service          # launchd/systemd start the service on first connection
//! clast-browser uninstall-service        # removes those units, keeps the state dir
//! clast-browser sessions list            # one line per workspace, see below
//! clast-browser sessions waiting         # who waits for a session, first to
//!     # last: since when (Unix milliseconds) and why
//! clast-browser sessions tabs ID         # one line per open tab, see below
//! clast-browser sessions end ID          # ends it after 10 s, unless cancelled
//! clast-browser sessions end ID --delete-space  # a project's own space, with
//!     # its logins and tabs; without the flag it is refused
//! clast-browser sessions cancel-end ID   # restores a session that is ending
//! clast-browser sessions revive ID       # a settled session is active again
//! clast-browser sessions grant ID NAME --role feature|app  # lets the program
//!     # NAME into workspace ID, which no window shows; prints its token
//! clast-browser sessions grants ID       # one line per grant: id, role, name
//! clast-browser sessions revoke ID GRANT # ends the grant and its connections
//! clast-browser journal list [--json]    # retained sessions and UTC days
//! clast-browser journal show ID [--json] # retained changes for one session
//! clast-browser journal save ID --from EVENT --to EVENT --name NAME [--force]
//!     # saves those events (inclusive) as workflows/NAME.json; prints its path
//!     # and the variables a replay needs
//! clast-browser run NAME [--session ID [--tab TAB]] [--var KEY=VALUE]...
//!     # replays a saved workflow without an agent, with the owner token like
//!     # journal save: in workspace ID, on TAB or a new tab; with no --session,
//!     # in a workspace of its own that ends afterwards
//! clast-browser notes watch [--tab TAB] [--once] [--json]
//!     # a line per note request sent, edited or reopened; see watch.rs
//! ```
//!
//! `journal save` names events by the ids `journal show --json` prints. It
//! refuses an event a replay cannot repeat, naming it. A navigation recorded
//! as an origin only (`journal.full_urls` off) is saved as a `url_N` variable,
//! listed in the output: `run` needs a `--var url_N=https://...` for it, as it
//! needs a `--var text_N=TEXT` for each text check whose text the journal hid,
//! a `--var value_N=TEXT` for each other variable the file lists, and `--var secret_N=VALUE` for each secret
//! (a value on a command line shows in the process list; keep real secrets
//! out of shared machines). It prints the workflow's receipt, with the evidence
//! handles when a step failed, and exits 1 then. A missing variable stops
//! the run at the step that needs it.
//!
//! A change (open, navigate, click, type, press, fill, select-option,
//! paste, upload, pointer, answer-dialog, close) takes a leading
//! `--action ID` of your choosing: 1 to 64 letters, digits, `-` or `_`.
//! Should the command die before it prints its answer, `receipt ID` tells
//! whether the change ran and whether repeating it is safe.
//!
//! A command whose action opens a JavaScript dialog (alert, confirm, prompt,
//! beforeunload) succeeds at once and prints `dialog_open: KIND` and the
//! dialog's message; answer it with `answer-dialog`.
//!
//! Each run is one connection, so it acts in the workspace
//! `CLAST_BROWSER_TOKEN` names. Without one, it joins the visible Clast
//! Browser window once the person allows it there, and keeps that grant for
//! later runs (see join.rs); with no window open it fails rather than act in
//! a new, empty workspace. `CLAST_BROWSER_MODE=own-space` asks for its
//! project's own space there instead of the window. With
//! `CLAST_BROWSER_UNATTENDED=1` it never joins or prompts: it acts only in a
//! private test workspace, the one `CLAST_BROWSER_TOKEN` names or else the
//! harness session's own, and fails at once otherwise (#610). At the
//! service's limit of sessions or memory it waits as long as
//! `CLAST_BROWSER_SESSION_WAIT` says (`5m`), else fails at once (#628).
//! `workspace` and `config` need neither. Paths come
//! from `clast_browser_sdk::Endpoint`.
//!
//! `config` reads the running service's settings with the owner token; with
//! no service running it shows `settings.toml` in the state directory and
//! the defaults. `config set` checks the value and rewrites that file in one
//! rename. Startup settings take effect at the next service start. The shell
//! reads `view.cursor_ref_actions` before each ref action.
//!
//! `sessions` uses the owner token from the state directory, so it needs
//! no `CLAST_BROWSER_TOKEN`. `list` prints one tab-separated line per
//! workspace: `id state provenance agents tabs created last_call glyph
//! color worktree branch needs`, with `state` `active`, `settled` or `ending`,
//! `provenance` `mcp_auto` or `explicit`, the times in Unix milliseconds,
//! `color` a name from the session palette, `needs` the open requests for
//! the person as `TAB:REASON` joined by commas, and `-` for no agent call
//! yet or nothing reported. `tabs ID` prints tab ID, URL and marked title
//! in open order, separated by tabs, with line breaks and tabs in fields
//! escaped. It does not start or wake the session's browser.

// First, so that its macros reach the other modules.
#[macro_use]
mod terminal;
mod join;
mod watch;
mod workflow;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use clast_browser_sdk::describe_compared;
use clast_browser_sdk::host::BrowserApp;
use clast_browser_sdk::{
    Area, BridgeOptions, Client, DeviceEmulation, Endpoint, Error, Evidence, EvidenceKind, Gesture,
    HumanReason, JoinRole, MediaFeatures, NetworkConditions, NetworkState, Origin, Provenance,
    SecretValue, SessionState, SnapshotScope, Tab, Target, Unit, WorkflowReport, WorkspaceEngine,
    WorkspaceOptions, describe_notice, describe_receipt, parse_workspace_engine, settings,
    workspace_engine_from_env,
};
use clast_browser_sdk::{
    Level, MISSED_EVENTS, MessageFilter, NetworkFilter, REQUEST_RULE_FORM, RequestRule,
    describe_accessibility, describe_certificate_hosts, describe_downloads, describe_inspected,
    describe_messages, describe_network, describe_request, describe_request_rules,
};
use clast_browser_sdk::{SETUP_ITEM_FORM, SetupItem, describe_test_setup};
use clast_browser_sdk::{ScriptsQuery, describe_scripts, describe_site_brief};
use clast_browser_sdk::{compare_screenshots, describe_recording, describe_trace};
use clast_browser_sdk::{
    describe_login_fill, describe_site_signin, describe_test_sign_in, login_fill_error,
    site_signin_error,
};
use clast_browser_service::daemon;

/// Each command on a line of its own, so changes that add commands merge.
const USAGE: &str = concat!(
    "usage: clast-browser ",
    "--version | ",
    "[COMMAND] --help | ",
    "serve --socket PATH --state-dir DIR [...] | ",
    "mcp [--unattended] [--mode visible|own-space | --engine auto|chromium|webkit|firefox] | ",
    "[--action ID] CHANGE | ",
    "receipt ID | ",
    "workspace [--engine auto|chromium|webkit|firefox] [--show-revealed-passwords | --unattended] | ",
    "claim [CODE] | ",
    "open [URL] | ",
    "navigate TAB URL | ",
    "snapshot TAB [--ref REF | --selector CSS] [--depth N] [--interactive] [--max N] [--since start|BASELINE] | ",
    "inspect TAB REF [--depth N] [--max-bytes N] | ",
    "inspect TAB --selector CSS [--depth N] [--max-bytes N] | ",
    "accessibility TAB [--json] | ",
    "click TAB REF | ",
    "type TAB REF TEXT | ",
    "press TAB [REF] KEY | ",
    "fill TAB REF TEXT | ",
    "fill-login TAB REF | ",
    "select-option TAB REF OPTION | ",
    "paste TAB [REF] TEXT | ",
    "upload TAB REF FILE... | ",
    "answer-dialog TAB accept|dismiss [TEXT] | ",
    "pointer TAB REF GESTURE [--border] [--frac] [--observation ID] | ",
    "screenshot TAB FILE [--ref REF | --full-page] | ",
    "trace TAB start|stop | ",
    "record TAB start|stop | ",
    "compare-screenshots BEFORE AFTER [--diff FILE] | ",
    "console --tab TAB [--min-level debug|info|warning|error] [--json] | ",
    "network TAB [--url TEXT] [--failed] [--since POINT] [--type TYPE] [--method METHOD] | ",
    "network-messages TAB ID [--since POINT] [--limit N] [--max-bytes N] | ",
    "request TAB ID [--max-bytes N] | ",
    "scripts TAB [--search TEXT] [--script ID] [--line N [--column N]] [--max-bytes N] [--limit N] | ",
    "run-page-script TAB SOURCE|- [--timeout-ms N] | ",
    "site-brief TAB [--json FILE] | ",
    "tabs | ",
    "downloads | ",
    "select TAB | ",
    "viewport TAB PRESET|WxH[@SCALE]|reset | ",
    "viewport-presets | ",
    "media TAB [--color-scheme dark|light|default] [--reduced-motion reduce|no-preference|default] | ",
    "device TAB [PRESET] [--touch on|default] [--user-agent mobile|default] | ",
    "emulate-network TAB online|offline|slow [--latency-ms N] [--download-kbps N] [--upload-kbps N] | ",
    "request-rules TAB [add RULE|- | remove ID | clear] | ",
    "test-setup TAB [add JSON|- | remove ID | clear] | ",
    "certificate-hosts [add HOST | remove HOST | clear] | ",
    "test-sign-in save ORIGIN... | ",
    "test-sign-in restore ID|- | ",
    "test-sign-in delete ID|- | ",
    "close TAB | ",
    "request-human TAB login|captcha|confirm|other [DETAIL] | ",
    "request-human TAB --resolved | ",
    "request-site-signin SITE | ",
    "config list | ",
    "config get KEY | ",
    "config set KEY VALUE | ",
    "bridge [--silence-limit SECONDS] [--newest-picture] | ",
    "install-service | ",
    "uninstall-service | ",
    "app show | ",
    "app set --socket SOCKET PROGRAM [ARG...] | ",
    "app reset | ",
    "stats | ",
    "sessions list | ",
    "sessions waiting | ",
    "sessions tabs ID | ",
    "sessions end ID [--delete-space] | ",
    "sessions cancel-end ID | ",
    "sessions revive ID | ",
    "sessions grant ID NAME --role feature|app | ",
    "sessions grants ID | ",
    "sessions revoke ID GRANT | ",
    "journal list [--json] | ",
    "journal show SESSION [--json] | ",
    "journal save SESSION --from EVENT --to EVENT --name NAME [--force] | ",
    "workflow (--file FILE | -) --tab TAB | ",
    "run NAME [--session ID [--tab TAB] | --engine ENGINE] [--var KEY=VALUE]... | ",
    "notes watch [--tab TAB] [--once] [--json]",
);

/// `serve` and `mcp` start their own runtimes, so they are dispatched
/// before the verbs' one.
fn main() -> ExitCode {
    let code = command();
    if terminal::failed() {
        return ExitCode::FAILURE;
    }
    code
}

fn command() -> ExitCode {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if asks_help(&args) {
        let serve = args[0] == "serve";
        println!("{}", if serve { daemon::USAGE } else { USAGE });
        return ExitCode::SUCCESS;
    }
    let mut raw = args.into_iter();
    match raw.next() {
        // SAFETY: dispatched first in the process; no thread runs yet.
        Some(first) if first == "serve" => unsafe { daemon::main(raw) },
        Some(first) if first == "firefox-host" => daemon::firefox_host(raw),
        Some(first) if first == "compare-screenshots" => compare(raw.collect()),
        Some(first) if first == "--version" => {
            if raw.next().is_some() {
                eprintln!("{USAGE}");
                return ExitCode::from(2);
            }
            println!("{}", clast_browser_sdk::BUILD_ID);
            ExitCode::SUCCESS
        }
        Some(first) if first == "mcp" => {
            let mut args: Vec<_> = raw.collect();
            let before = args.len();
            args.retain(|a| a != "--unattended");
            let unattended = match before - args.len() {
                0 => false,
                1 => true,
                _ => {
                    eprintln!("{USAGE}");
                    return ExitCode::from(2);
                }
            };
            let (engine, mode) = match args.as_slice() {
                [] => (None, None),
                [flag, engine] if flag == "--engine" => (Some(engine), None),
                [flag, mode] if flag == "--mode" => (None, Some(mode)),
                [first, mode, second, engine] | [second, engine, first, mode]
                    if first == "--mode" && second == "--engine" =>
                {
                    (Some(engine), Some(mode))
                }
                _ => {
                    eprintln!("{USAGE}");
                    return ExitCode::from(2);
                }
            };
            let engine = engine.map(|v| v.to_string_lossy());
            let mode = mode.map(|v| v.to_string_lossy());
            clast_browser_mcp::serve_unattended(engine.as_deref(), mode.as_deref(), unattended)
        }
        Some(first) if first == "bridge" => {
            let mut options = BridgeOptions::default();
            while let Some(flag) = raw.next() {
                if flag == "--newest-picture" {
                    options.newest_picture = true;
                    continue;
                }
                let seconds = raw.next().filter(|_| flag == "--silence-limit");
                let seconds = seconds.and_then(|s| s.to_str()?.parse::<u32>().ok());
                let Some(seconds @ 1..) = seconds else {
                    eprintln!("{USAGE}");
                    return ExitCode::from(2);
                };
                options.silence_limit = Some(Duration::from_secs(seconds.into()));
            }
            bridge(options)
        }
        _ => verbs(),
    }
}

/// Whether `--help` or `-h` stands anywhere but in a command's free text.
/// Asked before anything else: a tab, URL or id takes any word, so
/// `snapshot --help` would ask to join the person's window (#924).
fn asks_help(args: &[OsString]) -> bool {
    let args: Vec<_> = args.iter().map(|a| a.to_string_lossy()).collect();
    let args: Vec<&str> = args.iter().map(AsRef::as_ref).collect();
    let command = match args.as_slice() {
        ["--action", id, rest @ ..] if !is_help(id) => rest,
        all => all,
    };
    (0..command.len()).any(|i| is_help(command[i]) && !is_text(command, i))
}

fn is_help(arg: &str) -> bool {
    matches!(arg, "--help" | "-h")
}

/// Whether argument `i` is free text, or belongs to the program that
/// `app set` names.
fn is_text(command: &[&str], i: usize) -> bool {
    let (before, after) = (&command[..i], &command[i + 1..]);
    matches!(
        before,
        ["type" | "fill" | "select-option", _, _]
            | ["paste", _, _]
            | ["answer-dialog", _, "accept" | "dismiss"]
            | ["scripts", _, .., "--search"]
            | ["network", _, .., "--url"]
            | ["app", "set", "--socket", _, _, ..]
    ) || matches!(before, ["request-human", _, reason] if human_reason(reason).is_some())
        // With more after it, it stands where the ref does.
        || matches!((before, after), (["paste", _], []))
}

/// `bridge`: has its own runtime, because a read of standard input that the
/// other end holds open would keep the verbs' one from ending.
fn bridge(options: BridgeOptions) -> ExitCode {
    let runtime = tokio::runtime::Runtime::new().expect("start the runtime");
    let done = runtime.block_on(async {
        let endpoint = Endpoint::from_env()?;
        endpoint.ensure_service().await?;
        let (input, output) = (tokio::io::stdin(), tokio::io::stdout());
        endpoint.bridge(input, output, options).await
    });
    runtime.shutdown_background();
    match done {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("clast-browser: {e}");
            ExitCode::FAILURE
        }
    }
}

fn compare(args: Vec<OsString>) -> ExitCode {
    let (before, after, diff) = match args.as_slice() {
        [before, after] => (before, after, None),
        [before, after, flag, diff] if flag == "--diff" => (before, after, Some(Path::new(diff))),
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match compare_screenshots(Path::new(before), Path::new(after), diff) {
        Ok(result) => {
            println!("{result}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("clast-browser: {e}");
            ExitCode::FAILURE
        }
    }
}

#[tokio::main]
async fn verbs() -> ExitCode {
    let mut raw: Vec<OsString> = std::env::args_os().skip(1).collect();
    let action = match raw.as_slice() {
        [flag, id, ..] if flag == "--action" => {
            let id = id.to_str().map(str::to_owned);
            raw.drain(..2);
            Some(id)
        }
        _ => None,
    };
    // These arguments are native paths and need not be UTF-8.
    let file = match raw.as_slice() {
        [verb, _, path, ..]
            if verb == "screenshot" && (path == "--full-page" || path == "--ref") =>
        {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
        [verb, _, path, ..] if verb == "screenshot" => Some(PathBuf::from(path)),
        [verb, flag, path, ..] if verb == "workflow" && flag == "--file" => {
            Some(PathBuf::from(path))
        }
        _ => None,
    };
    let args: Option<Vec<&str>> = raw
        .iter()
        .enumerate()
        .map(|(i, a)| {
            if file.is_some() && i == 2 {
                Some("FILE")
            } else {
                a.to_str()
            }
        })
        .collect();
    let result = match (args, action) {
        (Some(args), None) => run(&args, None, file.as_deref()).await,
        (Some(args), Some(Some(id))) => run(&args, Some(&id), file.as_deref()).await,
        _ => Err(Failure::Usage),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(Failure::Usage) => {
            eprintln!("{USAGE}");
            ExitCode::from(2)
        }
        Err(Failure::PageScript) => ExitCode::FAILURE,
        Err(Failure::Sdk(e)) => {
            eprintln!("clast-browser: {e}");
            ExitCode::FAILURE
        }
        Err(Failure::Config(e) | Failure::Replay(e) | Failure::Workflow(e)) => {
            eprintln!("clast-browser: {e}");
            ExitCode::FAILURE
        }
    }
}

enum Failure {
    Usage,
    /// The script outcome and its marked detail have already been printed.
    PageScript,
    /// A replay's step failed; its receipt is already printed.
    Replay(String),
    Workflow(String),
    Sdk(Error),
    /// A bad setting (`config_invalid: KEY: ...`) or settings file.
    Config(String),
}

impl From<Error> for Failure {
    fn from(e: Error) -> Self {
        Failure::Sdk(e)
    }
}

/// Accepted command shapes, checked before any setup so a bad command
/// prints usage (exit 2) without touching the service.
fn valid(args: &[&str]) -> bool {
    matches!(
        args,
        ["open"]
            | ["open", _]
            | ["navigate", _, _]
            | ["click", _, _]
            | ["type", _, _, _]
            | ["press", _, _]
            | ["press", _, _, _]
            | ["fill", _, _, _]
            | ["select-option", _, _, _]
            | ["paste", _, _]
            | ["paste", _, _, _]
            | ["upload", _, _, _, ..]
            | ["answer-dialog", _, "accept" | "dismiss"]
            | ["answer-dialog", _, "accept" | "dismiss", _]
            | ["screenshot", _, _]
            | ["screenshot", _, _, "--ref", _]
            | ["screenshot", _, _, "--full-page"]
            | ["trace" | "record", _, "start" | "stop"]
            | ["request", _, _]
            | ["workflow", "--file", _, "--tab", _]
            | ["workflow", "-", "--tab", _]
            | ["tabs"]
            | ["downloads"]
            | ["close", _]
            | ["request-human", _, "--resolved"]
            | ["request-site-signin", _]
            | ["claim"]
            | ["claim", _]
            | ["fill-login", _, _]
            | ["select", _]
            | ["viewport", _, _]
            | ["viewport-presets"]
            | ["media", _, ..]
            | ["certificate-hosts"]
            | ["certificate-hosts", "add" | "remove", _]
            | ["certificate-hosts", "clear"]
            | ["run-page-script", _, _]
            | ["run-page-script", _, _, "--timeout-ms", _]
            | ["device", _, ..]
            | ["emulate-network", _, _, ..]
            | ["test-setup", _]
            | ["test-setup", _, "add" | "remove", _]
            | ["test-setup", _, "clear"]
            | ["request-rules", _]
            | ["request-rules", _, "add" | "remove", _]
            | ["request-rules", _, "clear"]
            | ["test-sign-in", "save", _, ..]
            | ["test-sign-in", "restore" | "delete", _]
            | ["receipt", _]
            | ["config", "list"]
            | ["config", "get", _]
            | ["config", "set", _, _]
            | ["install-service"]
            | ["uninstall-service"]
            | ["app", "show" | "reset"]
            | ["app", "set", "--socket", _, _, ..]
            | ["sessions", "list" | "waiting"]
            | ["sessions", "tabs", _]
            | ["stats"]
            | ["accessibility", _]
            | ["accessibility", _, "--json"]
            | ["sessions", "end", _]
            | ["sessions", "end", _, "--delete-space"]
            | ["sessions", "cancel-end", _]
            | ["sessions", "revive", _]
            | ["sessions", "grant", _, _, "--role", "feature" | "app"]
            | ["sessions", "grants", _]
            | ["sessions", "revoke", _, _]
            | ["journal", "list"]
            | ["journal", "list", "--json"]
            | ["journal", "show", _, "--json"]
    ) || matches!(args, ["journal", "show", id] if *id != "--json")
        || matches!(args, ["workspace", options @ ..] if workspace_options(options).is_some())
        || matches!(args, ["snapshot", _, options @ ..] if scope(options).is_some())
        || matches!(args, ["inspect", _, options @ ..] if inspected(options).is_some())
        || matches!(args, ["request-human", _, reason] | ["request-human", _, reason, _] if human_reason(reason).is_some())
        || matches!(args, ["pointer", _, _, gesture, options @ ..] if point(gesture, options).is_some())
        || matches!(args, ["network", _, options @ ..] if network_filter(options).is_some())
        || matches!(args, ["console", "--tab", t, options @ ..] if !t.starts_with('-') && console_options(options).is_some())
        || matches!(args, ["network-messages", _, _, options @ ..] if message_filter(options).is_some())
        || matches!(args, ["request", _, _, "--max-bytes", n] if n.parse::<u64>().is_ok())
        || matches!(args, ["scripts", _, options @ ..] if scripts_query(options).is_some())
        || matches!(args, ["site-brief", tab] | ["site-brief", tab, "--json", _] if !tab.starts_with('-'))
        || matches!(args, ["notes", "watch", options @ ..] if watch::options(options).is_some())
        || matches!(args, ["journal", "save", _, options @ ..] if save_options(options).is_some())
        || matches!(args, ["run", name, options @ ..] if !name.starts_with('-') && run_options(options).is_some_and(|o| o.session.is_some() || o.tab.is_none()))
}

/// `journal save`'s options.
struct SaveOptions<'a> {
    from: &'a str,
    to: &'a str,
    name: &'a str,
    force: bool,
}

/// `--from EVENT --to EVENT --name NAME [--force]`, each once.
fn save_options<'a>(options: &[&'a str]) -> Option<SaveOptions<'a>> {
    let (mut from, mut to, mut name, mut force) = (None, None, None, false);
    let mut rest = options.iter();
    while let Some(option) = rest.next() {
        let slot = match *option {
            "--force" if !force => {
                force = true;
                continue;
            }
            "--from" => &mut from,
            "--to" => &mut to,
            "--name" => &mut name,
            _ => return None,
        };
        if slot.is_some() {
            return None;
        }
        *slot = Some(*rest.next()?);
    }
    Some(SaveOptions {
        from: from?,
        to: to?,
        name: name?,
        force,
    })
}

/// `run`'s options: `--session ID` or `--engine ENGINE`, `--tab TAB` once, and `--var KEY=VALUE` for each
/// variable, a `secret_N` going to the workflow's secrets.
#[derive(Default)]
struct RunOptions {
    session: Option<String>,
    engine: Option<WorkspaceEngine>,
    tab: Option<String>,
    vars: BTreeMap<String, String>,
    secrets: BTreeMap<String, SecretValue>,
}

fn run_options(options: &[&str]) -> Option<RunOptions> {
    let mut out = RunOptions::default();
    let mut rest = options.iter();
    while let Some(option) = rest.next() {
        match *option {
            "--session" if out.session.is_none() && out.engine.is_none() => {
                out.session = Some((*rest.next()?).to_owned());
            }
            "--engine" if out.engine.is_none() && out.session.is_none() => {
                out.engine = parse_workspace_engine(Some(rest.next()?)).ok()?;
            }
            "--tab" if out.tab.is_none() => out.tab = Some((*rest.next()?).to_owned()),
            "--var" => {
                let (key, value) = rest.next()?.split_once('=')?;
                let fresh = if key.starts_with("secret_") {
                    out.secrets
                        .insert(key.to_owned(), SecretValue(value.to_owned()))
                        .is_none()
                } else {
                    out.vars.insert(key.to_owned(), value.to_owned()).is_none()
                };
                if key.is_empty() || !fresh {
                    return None;
                }
            }
            _ => return None,
        }
    }
    Some(out)
}

/// `request-human`'s reason.
fn human_reason(reason: &str) -> Option<HumanReason> {
    Some(match reason {
        "login" => HumanReason::Login,
        "captcha" => HumanReason::Captcha,
        "confirm" => HumanReason::Confirm,
        "other" => HumanReason::Other,
        _ => return None,
    })
}

/// The verbs that change something and so may carry `--action ID`.
fn takes_action(args: &[&str]) -> bool {
    let set_up = matches!(
        args,
        ["test-setup", _, _, ..] | ["certificate-hosts", _, ..]
    );
    // Without a change it lists the rules.
    let rules = matches!(args, ["request-rules", _, _, ..]);
    set_up
        || rules
        || matches!(
            args.first(),
            Some(
                &("open"
                    | "navigate"
                    | "viewport"
                    | "media"
                    | "device"
                    | "emulate-network"
                    | "click"
                    | "type"
                    | "press"
                    | "fill"
                    | "fill-login"
                    | "select-option"
                    | "paste"
                    | "upload"
                    | "pointer"
                    | "answer-dialog"
                    | "close")
            )
        )
}

/// `pointer`'s gesture (JSON) and options: `--border`, `--frac`,
/// `--observation ID`.
fn point(gesture: &str, options: &[&str]) -> Option<(Gesture, Origin, Unit, Option<String>)> {
    let gesture = serde_json::from_str(gesture).ok()?;
    // The button would go up when this invocation's connection ends.
    if matches!(gesture, Gesture::Down { .. } | Gesture::Up { .. }) {
        return None;
    }
    let (mut origin, mut unit, mut observation) = (Origin::Content, Unit::Px, None);
    let mut rest = options.iter();
    while let Some(option) = rest.next() {
        match *option {
            "--border" => origin = Origin::Border,
            "--frac" => unit = Unit::Frac,
            "--observation" if observation.is_none() => {
                observation = Some((*rest.next()?).to_owned());
            }
            _ => return None,
        }
    }
    Some((gesture, origin, unit, observation))
}

/// `network-messages`' options: `--since POINT`, `--limit N`, `--max-bytes N`.
fn message_filter<'a>(options: &[&'a str]) -> Option<MessageFilter<'a>> {
    let mut filter = MessageFilter::default();
    let mut rest = options.iter();
    while let Some(option) = rest.next() {
        let value = rest.next()?;
        match *option {
            "--since" if filter.since.is_none() => filter.since = Some(value),
            "--limit" if filter.limit.is_none() => filter.limit = Some(value.parse().ok()?),
            "--max-bytes" if filter.max_bytes.is_none() => {
                filter.max_bytes = Some(value.parse().ok()?);
            }
            _ => return None,
        }
    }
    Some(filter)
}

/// `network`'s options: `--url TEXT`, `--failed`, `--since POINT`,
/// `--type TYPE`, `--method METHOD`.
fn network_filter<'a>(options: &[&'a str]) -> Option<NetworkFilter<'a>> {
    let mut filter = NetworkFilter::default();
    let mut rest = options.iter();
    while let Some(option) = rest.next() {
        match *option {
            "--url" if filter.url_contains.is_none() => filter.url_contains = Some(rest.next()?),
            "--failed" => filter.failed_only = true,
            "--since" if filter.since.is_none() => filter.since = Some(rest.next()?),
            "--type" if filter.resource_type.is_none() => {
                filter.resource_type = Some(rest.next()?);
            }
            "--method" if filter.method.is_none() => filter.method = Some(rest.next()?),
            _ => return None,
        }
    }
    Some(filter)
}

/// `scripts`' options; the service checks which go together.
fn scripts_query(options: &[&str]) -> Option<ScriptsQuery> {
    let mut query = ScriptsQuery::default();
    let mut rest = options.iter();
    while let Some(option) = rest.next() {
        let value = *rest.next()?;
        match *option {
            "--search" => query.search = Some(value.to_owned()),
            "--script" => query.script = Some(value.to_owned()),
            "--line" => query.line = Some(value.parse().ok()?),
            "--column" => query.column = Some(value.parse().ok()?),
            "--max-bytes" => query.max_bytes = Some(value.parse().ok()?),
            "--limit" => query.limit = Some(value.parse().ok()?),
            _ => return None,
        }
    }
    Some(query)
}

/// `snapshot`'s options: `--ref REF` or `--selector CSS`, `--depth N`,
/// `--interactive`, `--max N`, `--since start|BASELINE`.
fn scope(options: &[&str]) -> Option<SnapshotScope> {
    let mut scope = SnapshotScope::default();
    let mut rest = options.iter();
    while let Some(option) = rest.next() {
        match *option {
            "--interactive" => scope.interactive = true,
            "--ref" | "--selector" if scope.root.is_some() => return None,
            "--ref" => scope.root = Some(Target::Ref((*rest.next()?).to_owned())),
            "--selector" => scope.root = Some(Target::Selector((*rest.next()?).to_owned())),
            "--depth" => scope.depth = Some(rest.next()?.parse().ok()?),
            "--max" => scope.max_items = Some(rest.next()?.parse().ok()?),
            "--since" => scope.since = Some((*rest.next()?).to_owned()),
            _ => return None,
        }
    }
    Some(scope)
}

/// `inspect`'s target, `REF` or `--selector CSS`, then its `--depth N` and
/// `--max-bytes N`.
fn inspected(options: &[&str]) -> Option<(Target, Option<u32>, Option<u64>)> {
    let (target, rest) = match options {
        ["--selector", css, rest @ ..] => (Target::Selector((*css).to_owned()), rest),
        [r, rest @ ..] if !r.starts_with("--") => (Target::Ref((*r).to_owned()), rest),
        _ => return None,
    };
    let (mut depth, mut max_bytes) = (None, None);
    let mut rest = rest.iter();
    while let Some(option) = rest.next() {
        match *option {
            "--depth" => depth = Some(rest.next()?.parse().ok()?),
            "--max-bytes" => max_bytes = Some(rest.next()?.parse().ok()?),
            _ => return None,
        }
    }
    Some((target, depth, max_bytes))
}

/// `workspace`'s options: `--engine` once, then one of
/// `--show-revealed-passwords` and `--unattended` (#610).
#[derive(Debug, Default, PartialEq)]
struct WorkspaceArgs<'a> {
    engine: Option<&'a str>,
    show: bool,
    unattended: bool,
}

fn workspace_options<'a>(args: &[&'a str]) -> Option<WorkspaceArgs<'a>> {
    let mut out = WorkspaceArgs::default();
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        match *arg {
            "--engine" if out.engine.is_none() => out.engine = Some(rest.next()?),
            "--show-revealed-passwords" if !out.show && !out.unattended => out.show = true,
            "--unattended" if !out.show && !out.unattended => out.unattended = true,
            _ => return None,
        }
    }
    parse_workspace_engine(out.engine).ok()?;
    Some(out)
}

fn console_options(options: &[&str]) -> Option<(Option<Level>, bool)> {
    let (level, json) = match options {
        [] => (None, false),
        ["--json"] => (None, true),
        ["--min-level", level] => (Some(*level), false),
        ["--min-level", level, "--json"] | ["--json", "--min-level", level] => (Some(*level), true),
        _ => return None,
    };
    let level = match level {
        None => None,
        Some("debug") => Some(Level::Debug),
        Some("info") => Some(Level::Info),
        Some("warning") => Some(Level::Warning),
        Some("error") => Some(Level::Error),
        Some(_) => return None,
    };
    Some((level, json))
}

fn media_options(options: &[&str]) -> Result<MediaFeatures, Error> {
    let mut features = MediaFeatures::default();
    let mut args = options.iter().copied();
    while let Some(flag) = args.next() {
        let value = args
            .next()
            .ok_or_else(|| Error::Protocol(format!("{flag} needs a value")))?;
        match flag {
            "--color-scheme" if features.color_scheme.is_none() => {
                features.color_scheme = Some(
                    serde_json::from_value(value.into())
                        .map_err(|why| Error::Protocol(format!("{flag}: {why}")))?,
                );
            }
            "--reduced-motion" if features.reduced_motion.is_none() => {
                features.reduced_motion = Some(
                    serde_json::from_value(value.into())
                        .map_err(|why| Error::Protocol(format!("{flag}: {why}")))?,
                );
            }
            _ => {
                return Err(Error::Protocol(format!(
                    "unknown or repeated media option {flag}"
                )));
            }
        }
    }
    if features.is_empty() {
        return Err(Error::Protocol(
            "give --color-scheme or --reduced-motion".into(),
        ));
    }
    Ok(features)
}

fn stdin_error(e: std::io::Error) -> Error {
    Error::Protocol(format!("reading standard input: {e}"))
}

fn file_error(path: impl Into<PathBuf>) -> impl FnOnce(std::io::Error) -> Error {
    let path = path.into();
    move |source| Error::File { path, source }
}

/// An argument's text, or standard input for `-`.
fn text_or_stdin(argument: &str) -> Result<String, Error> {
    match argument {
        "-" => std::io::read_to_string(std::io::stdin()).map_err(stdin_error),
        text => Ok(text.to_owned()),
    }
}

/// `run-page-script`'s source. The service refuses a longer one as well, but
/// standard input may never end.
fn page_script(source: &str) -> Result<String, Error> {
    const MAX_BYTES: u64 = 32 << 10;
    if source != "-" {
        return Ok(source.to_owned());
    }
    let mut bytes = Vec::new();
    let mut input = std::io::stdin().take(MAX_BYTES + 1);
    input.read_to_end(&mut bytes).map_err(stdin_error)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(Error::Protocol(
            "page script source must be at most 32 KiB".into(),
        ));
    }
    String::from_utf8(bytes)
        .map_err(|_| Error::Protocol("page script source must be UTF-8 text".into()))
}

/// `request-rules TAB add`'s rule: JSON, or `-` for standard input.
fn request_rule(json: &str) -> Result<RequestRule, Error> {
    let json = text_or_stdin(json)?;
    // The parser's own words could quote a header or a body.
    let form = |_| format!("a request rule is {REQUEST_RULE_FORM}");
    let rule: Result<RequestRule, String> = serde_json::from_str(&json).map_err(form);
    rule.and_then(RequestRule::checked).map_err(Error::Protocol)
}

/// `test-setup TAB add`'s item: JSON, or `-` for standard input.
fn setup_item(json: &str) -> Result<SetupItem, Error> {
    let json = text_or_stdin(json)?;
    let form = |_| format!("a setup item is {SETUP_ITEM_FORM}");
    let item = serde_json::from_str::<SetupItem>(&json).map_err(form);
    item.and_then(SetupItem::checked).map_err(Error::Protocol)
}

/// The preset and overrides of a `device` call, checked before it connects.
fn device_options<'a>(options: &[&'a str]) -> Result<(Option<&'a str>, DeviceEmulation), Error> {
    let (preset, mut flags) = match options {
        [preset, flags @ ..] if !preset.starts_with("--") => (Some(*preset), flags),
        flags => (None, flags),
    };
    let mut device = DeviceEmulation::default();
    while let [flag, rest @ ..] = flags {
        if !matches!(*flag, "--touch" | "--user-agent") {
            return Err(Error::Protocol(format!("unknown device option {flag}")));
        }
        let [value, rest @ ..] = rest else {
            return Err(Error::Protocol(format!("{flag} needs a value")));
        };
        let bad = |why| Error::Protocol(format!("{flag}: {why}"));
        match *flag {
            "--touch" if device.touch.is_none() => {
                device.touch = Some(serde_json::from_value((*value).into()).map_err(bad)?);
            }
            "--user-agent" if device.user_agent.is_none() => {
                device.user_agent = Some(serde_json::from_value((*value).into()).map_err(bad)?);
            }
            _ => {
                return Err(Error::Protocol(format!("repeated device option {flag}")));
            }
        }
        flags = rest;
    }
    device.with_preset(preset).map_err(Error::Protocol)?;
    Ok((preset, device))
}

/// The conditions of an `emulate-network` call, checked before it connects.
fn network_conditions(state: &str, options: &[&str]) -> Result<NetworkConditions, Error> {
    let bad = |why: String| Error::Protocol(why);
    let state = serde_json::from_value::<NetworkState>(state.into());
    let state = state.map_err(|_| bad("give online, offline or slow".into()))?;
    let mut network = NetworkConditions {
        state,
        ..Default::default()
    };
    for option in options.chunks(2) {
        let value = match option[0] {
            "--latency-ms" => &mut network.latency_ms,
            "--download-kbps" => &mut network.download_kbps,
            "--upload-kbps" => &mut network.upload_kbps,
            other => return Err(bad(format!("unknown network option {other}"))),
        };
        if value.is_some() {
            return Err(bad(format!("repeated network option {}", option[0])));
        }
        let given = option.get(1).and_then(|n| n.parse().ok());
        *value = Some(given.ok_or_else(|| bad(format!("{} needs a whole number", option[0])))?);
    }
    network.checked().map_err(bad)
}

async fn run(args: &[&str], action: Option<&str>, file: Option<&Path>) -> Result<(), Failure> {
    if !valid(args) || (action.is_some() && !takes_action(args)) {
        return Err(Failure::Usage);
    }
    let workflow = if args.first() == Some(&"workflow") {
        Some(workflow::Input::read(file).await?)
    } else {
        None
    };
    // A fixed list: no service needed (#612).
    if args == ["viewport-presets"] {
        for p in clast_browser_sdk::VIEWPORT_PRESETS {
            let v = p.viewport;
            println!(
                "{}\t{}\t{}x{}@{}",
                p.name, p.kind, v.width, v.height, v.scale
            );
        }
        return Ok(());
    }
    // Refused before anything starts the service or asks to join.
    if let ["viewport", _, choice] = args {
        clast_browser_sdk::parse_viewport(choice).map_err(Error::Protocol)?;
    }
    let media = match args {
        ["media", _, options @ ..] => media_options(options)?,
        _ => MediaFeatures::default(),
    };
    let script_timeout = match args {
        ["run-page-script", _, _, "--timeout-ms", ms] => {
            Some(ms.parse::<u64>().map_err(|_| Failure::Usage)?)
        }
        _ => None,
    };
    let script = match args {
        ["run-page-script", _, source, ..] => page_script(source)?,
        _ => String::new(),
    };
    let (preset, device) = match args {
        ["device", _, options @ ..] => device_options(options)?,
        _ => (None, DeviceEmulation::default()),
    };
    let network = match args {
        ["emulate-network", _, state, options @ ..] => network_conditions(state, options)?,
        _ => NetworkConditions::default(),
    };
    let item = match args {
        ["test-setup", _, "add", item] => Some(setup_item(item)?),
        _ => None,
    };
    let rule = match args {
        ["request-rules", _, "add", rule] => Some(request_rule(rule)?),
        _ => None,
    };
    let mut typed = String::new();
    if matches!(args, ["test-sign-in", "restore" | "delete", "-"]) {
        std::io::stdin()
            .read_line(&mut typed)
            .map_err(|e| Error::Protocol(format!("reading the id: {e}")))?;
    }
    let sign_in = |id: &str| match id {
        "-" => typed.trim().to_owned(),
        id => id.to_owned(),
    };
    let endpoint = Endpoint::from_env()?;
    if args.first() == Some(&"config") {
        return config(&endpoint, args).await;
    }
    // The units start the service themselves (#933).
    if args == ["install-service"] {
        for file in endpoint.install_service().await? {
            println!("{}", file.display());
        }
        eprintln!(
            "clast-browser: the service now starts on the first connection to {}",
            endpoint.socket.display()
        );
        return Ok(());
    }
    if args == ["uninstall-service"] {
        let removed = endpoint.uninstall_service().await?;
        if removed.is_empty() {
            eprintln!("clast-browser: no service units were installed");
        }
        for file in removed {
            println!("{}", file.display());
        }
        return Ok(());
    }
    // Every other command talks to the service: start it if needed (#925),
    // after the checks that need no service.
    if args.first() == Some(&"sessions") {
        endpoint.ensure_service().await?;
        return sessions(&endpoint, args).await;
    }
    if args == ["stats"] {
        endpoint.ensure_service().await?;
        let stats = endpoint.stats().await?;
        print!("{}", stats_table(&stats));
        explain_stats(&stats);
        return Ok(());
    }
    // Unattended (#610): these act outside a private test workspace (a
    // replay with the owner token, a person's notes, a shared tab, the app
    // that shows windows to the person).
    let unattended = clast_browser_sdk::unattended_from_env();
    if unattended && matches!(args, ["run" | "notes" | "claim" | "app", ..]) {
        return Err(Error::Protocol(format!(
            "an unattended run works only in a private test workspace, so `{}` is not available; unset CLAST_BROWSER_UNATTENDED to use it",
            args[0]
        ))
        .into());
    }
    if args.first() == Some(&"app") {
        endpoint.ensure_service().await?;
        return browser_app(&endpoint, args).await;
    }
    if args.first() == Some(&"run") {
        return replay(&endpoint, args).await;
    }
    if args.first() == Some(&"journal") {
        endpoint.ensure_service().await?;
        return journal(&endpoint, args).await;
    }
    // Copying the tab was the person's approval: no prompt (#565).
    // Without CODE it reads the code from stdin, out of the process list.
    if let ["claim", code @ ..] = args {
        let mut line = String::new();
        let code = match code {
            [code] => *code,
            _ => {
                std::io::stdin()
                    .read_line(&mut line)
                    .map_err(|e| Error::Protocol(format!("reading the code: {e}")))?;
                line.trim()
            }
        };
        endpoint.ensure_service().await?;
        let grant = Client::pair(&endpoint.socket)
            .await?
            .claim_tab_grant(code)
            .await?;
        println!("export CLAST_BROWSER_TOKEN={}", grant.token);
        // On stderr: stdout is evaluated by the shell.
        let notes = async {
            let mut agent = Client::connect(&endpoint.socket, &grant.token).await?;
            let tab = match agent.role() {
                clast_browser_sdk::Role::Tab { tab, .. } => tab.clone(),
                _ => return Err(Error::Protocol("expected a tab grant".into())),
            };
            let notes = agent.notes().list_notes(false).await?;
            Ok(clast_browser_mcp::waiting_notes(&notes, &tab))
        };
        match notes.await {
            Ok(Some(waiting)) => terminal::write_error(&(terminal::visible(&waiting) + "\n")),
            Ok(None) => {}
            Err(e) => eprintln!("the tab's notes could not be read: {e}"),
        }
        return Ok(());
    }
    if let ["workspace", options @ ..] = args {
        let options = workspace_options(options).expect("checked by valid()");
        let mode = std::env::var_os("CLAST_BROWSER_MODE").filter(|m| !m.is_empty());
        if (unattended || options.unattended) && mode.is_some() {
            return Err(Error::Protocol(
                "an unattended run works in a private test workspace, so unset CLAST_BROWSER_MODE"
                    .into(),
            )
            .into());
        }
        if unattended && options.show {
            return Err(Error::Protocol(
                "--show-revealed-passwords makes an ordinary workspace; unset CLAST_BROWSER_UNATTENDED to use it".into(),
            )
            .into());
        }
        if options.unattended || unattended {
            let env = std::env::var("CLAST_BROWSER_ENGINE").ok();
            let engine = clast_browser_sdk::unattended_engine(options.engine, env.as_deref())
                .map_err(Error::Protocol)?;
            endpoint.ensure_service().await?;
            // Always a new one: a configured token is not reused here.
            let fresh = Endpoint {
                token: None,
                ..endpoint
            };
            let token = unattended_token(&fresh, None, engine).await?;
            println!("export CLAST_BROWSER_TOKEN={token}");
            return Ok(());
        }
        let engine = parse_workspace_engine(options.engine).map_err(Error::Protocol)?;
        let show = options.show;
        let engine = workspace_engine_from_env(engine)?;
        endpoint.ensure_service().await?;
        let token = if show {
            endpoint.test_workspace_token(engine).await?
        } else {
            Endpoint {
                token: None,
                ..endpoint
            }
            .workspace_token_on(engine)
            .await?
        };
        println!("export CLAST_BROWSER_TOKEN={token}");
        return Ok(());
    }
    // It finds the agent's workspace itself, so it needs no token.
    if let ["notes", "watch", options @ ..] = args {
        let options = watch::options(options).expect("checked by valid()");
        return Ok(watch::run(&endpoint, &options).await?);
    }
    // Unattended (#610): a private test workspace, never a join or a kept
    // grant. Without a token, the harness session's own private one, so
    // the next command reaches the same tabs.
    let unattended = clast_browser_sdk::unattended_from_env();
    let token = if unattended {
        if std::env::var_os("CLAST_BROWSER_MODE").is_some_and(|m| !m.is_empty()) {
            return Err(Error::Protocol(
                "an unattended run works in a private test workspace, so unset CLAST_BROWSER_MODE"
                    .into(),
            )
            .into());
        }
        endpoint.ensure_service().await?;
        let key = clast_browser_sdk::session_key(|name| std::env::var(name).ok());
        if endpoint.token.is_none() && key.is_none() {
            return Err(Error::Protocol(
                "an unattended run needs CLAST_BROWSER_TOKEN from `clast-browser workspace --unattended`, so every command reaches the same private test workspace".into(),
            )
            .into());
        }
        let env = std::env::var("CLAST_BROWSER_ENGINE").ok();
        let engine =
            clast_browser_sdk::unattended_engine(None, env.as_deref()).map_err(Error::Protocol)?;
        Some(unattended_token(&endpoint, key.as_deref(), engine).await?)
    } else {
        None
    };
    // Without a token, the visible shell's workspace by the person's
    // approval (#952); never a new, empty headless one. A service that
    // cannot start has no shell to join either.
    let token = match token.or_else(|| endpoint.token.clone()) {
        Some(token) => {
            endpoint.ensure_service().await?;
            token
        }
        None => {
            let joined = match endpoint.ensure_service().await {
                Ok(_) => join::shell_token(&endpoint, "clast-browser").await?,
                Err(e)
                    if matches!(e, Error::Binary(_))
                        || e.code() == Some(clast_browser_sdk::ErrorCode::ServiceOutdated) =>
                {
                    return Err(e.into());
                }
                // A token alone would not help here.
                Err(e @ Error::File { .. }) => {
                    eprintln!("clast-browser: {e}");
                    None
                }
                Err(_) => None,
            };
            joined.ok_or_else(|| {
                Error::Protocol(
                    if cfg!(windows) {
                        "set CLAST_BROWSER_TOKEN first; in PowerShell: $env:CLAST_BROWSER_TOKEN = (clast-browser workspace) -replace '.*='"
                    } else if cfg!(target_os = "macos") {
                        "set CLAST_BROWSER_TOKEN first (eval \"$(clast-browser workspace)\"), or open the Clast Browser window to join it"
                    } else {
                        // The window takes no joins here.
                        "set CLAST_BROWSER_TOKEN first, for a workspace of your own: eval \"$(clast-browser workspace)\""
                    }
                    .into(),
                )
            })?
        }
    };
    // Says who this agent is (#907).
    let context = clast_browser_sdk::agent_context("clast-browser");
    let mut c = if unattended {
        Client::connect_private(&endpoint.socket, &token, context).await?
    } else {
        Client::connect_reporting(&endpoint.socket, &token, context).await?
    };
    if let Some(action) = action {
        c.set_action(action);
    }
    let tab = |t: &str| Tab(t.to_owned());
    // One SDK call per command; its notice is printed whether it succeeded.
    let result: Result<(), Failure> = async {
        match args {
            ["open"] | ["open", _] => println!("{}", c.open_tab(args.get(1).copied()).await?.0),
            ["navigate", t, url] => c.navigate(&tab(t), url).await?,
            ["workflow", .., "--tab", t] => {
                workflow
                    .expect("read before connecting")
                    .run(&mut c, &tab(t))
                    .await?;
            }
            ["snapshot", t, options @ ..] => {
                let scope = scope(options).expect("checked by valid()");
                let asked = scope.since.is_some();
                let snap = c.snapshot_scoped(&tab(t), scope).await?;
                println!("url: {}", snap.url);
                if asked {
                    print!("{}", describe_compared(&snap));
                }
                if snap.omitted > 0 {
                    println!("omitted: {} lines", snap.omitted);
                }
                if !snap.content.text.is_empty() || snap.compared.is_none() {
                    println!("{}", snap.content.marked());
                }
            }
            ["inspect", t, options @ ..] => {
                let (target, depth, max) = inspected(options).expect("checked by valid()");
                let found = c.inspect().element(&tab(t), target, depth, max).await?;
                println!("{}", describe_inspected(&found));
            }
            ["accessibility", t, json @ ..] => {
                let report = c.inspect().accessibility(&tab(t)).await?;
                if json.is_empty() {
                    println!("{}", describe_accessibility(&report));
                } else {
                    println!("{}", serde_json::json!(report));
                }
            }
            ["click", t, r] => c.click(&tab(t), r).await?,
            ["type", t, r, text] => c.type_text(&tab(t), r, text).await?,
            ["press", t, key] => c.press(&tab(t), None, key).await?,
            ["press", t, r, key] => c.press(&tab(t), Some(r), key).await?,
            ["fill", t, r, text] => println!("{}", c.fill(&tab(t), r, text).await?.marked()),
            ["select-option", t, r, option] => {
                let (value, _) = c.select_option(&tab(t), r, option).await?;
                println!("{}", value.marked());
            }
            ["paste", t, text] => c.paste(&tab(t), None, text).await?,
            ["paste", t, r, text] => c.paste(&tab(t), Some(r), text).await?,
            ["upload", t, r, files @ ..] => {
                let paths: Vec<&std::path::Path> = files.iter().map(std::path::Path::new).collect();
                c.upload_paths(&tab(t), r, &paths).await?;
            }
            ["pointer", t, r, gesture, options @ ..] => {
                let (gesture, origin, unit, observation) =
                    point(gesture, options).expect("checked by valid()");
                let input = c
                    .pointer_observed(&tab(t), r, gesture, origin, unit, observation.as_deref())
                    .await?;
                println!("input: {input}");
            }
            ["answer-dialog", t, verdict, text @ ..] => {
                let accept = *verdict == "accept";
                c.answer_dialog(&tab(t), accept, text.first().copied())
                    .await?
            }
            ["screenshot", t, _, rest @ ..] => {
                let area = match rest {
                    ["--ref", r] => Area::Element((*r).to_owned()),
                    ["--full-page"] => Area::FullPage,
                    _ => Area::Viewport,
                };
                let shot = c.screenshot_of(&tab(t), area).await?;
                let file = file.expect("set for screenshot");
                let saved = tokio::fs::write(file, shot.png).await;
                saved.map_err(file_error(file))?;
                if let Some(e) = shot.element {
                    let b = e.content;
                    println!("observation: {}", e.observation);
                    println!("scale: {}", e.scale);
                    println!("content: {} {} {} {}", b.x, b.y, b.width, b.height);
                }
            }
            ["trace", t, "start"] => {
                c.recording().chromium_trace_start(&tab(t)).await?;
                println!("started on tab {t}");
            }
            ["trace", t, "stop"] => {
                println!(
                    "{}",
                    describe_trace(&c.recording().chromium_trace_stop(&tab(t)).await?)
                );
            }
            ["record", t, "start"] => {
                c.recording().chromium_record_start(&tab(t)).await?;
                println!("started on tab {t}");
            }
            ["record", t, "stop"] => {
                println!(
                    "{}",
                    describe_recording(&c.recording().chromium_record_stop(&tab(t)).await?)
                );
            }
            ["console", "--tab", t, options @ ..] => {
                let (min_level, json) = console_options(options).expect("checked by valid()");
                let log = c.inspect().console(&tab(t), min_level).await?;
                if json {
                    terminal::print_json(
                        &serde_json::to_string(&log).expect("console log serializes"),
                    );
                } else {
                    print_console(&log);
                }
            }
            ["network", t, options @ ..] => {
                let filter = network_filter(options).expect("checked by valid()");
                println!(
                    "{}",
                    describe_network(&c.inspect().network(&tab(t), filter).await?)
                );
            }
            ["network-messages", t, id, options @ ..] => {
                let filter = message_filter(options).expect("checked by valid()");
                let read = c.inspect().network_messages(&tab(t), id, filter).await?;
                println!("{}", describe_messages(&read));
            }
            ["request", t, id, rest @ ..] => {
                let max = rest.last().and_then(|n| n.parse().ok());
                let details = c.inspect().request_details(&tab(t), id, max).await?;
                println!("{}", describe_request(&details));
            }
            ["scripts", t, options @ ..] => {
                let query = scripts_query(options).expect("checked by valid()");
                let searched = query.search.is_some();
                let scripts = c.inspect().scripts(&tab(t), query).await?;
                println!("{}", describe_scripts(&scripts, searched));
            }
            ["site-brief", t, options @ ..] => {
                let brief = c.inspect().site_brief(&tab(t)).await?;
                if let ["--json", file] = options {
                    let json = serde_json::to_vec_pretty(&brief)
                        .map_err(|e| Error::Protocol(e.to_string()))?;
                    let saved = tokio::fs::write(file, json).await;
                    saved.map_err(file_error(file))?;
                }
                println!("{}", describe_site_brief(&brief));
            }
            ["tabs"] => {
                for t in c.list_tabs().await? {
                    let incarnation = t.incarnation.unwrap_or_default();
                    let (tab, url, title) = (t.tab.0, t.url, t.title.marked());
                    let crashed = if t.crashed { "\tcrashed" } else { "" };
                    println!("{tab}\t{incarnation}\t{url}\t{title}{crashed}");
                }
            }
            ["downloads"] => println!("{}", describe_downloads(&c.list_downloads().await?)),
            ["viewport", t, choice] => {
                let viewport =
                    clast_browser_sdk::parse_viewport(choice).map_err(Error::Protocol)?;
                c.set_viewport(&tab(t), viewport).await?;
            }
            ["certificate-hosts", change @ ..] => {
                let automation = c.automation();
                let hosts = match change {
                    ["add", host] => automation.add_certificate_host(host).await?,
                    ["remove", host] => automation.remove_certificate_hosts(Some(host)).await?,
                    ["clear"] => automation.remove_certificate_hosts(None).await?,
                    _ => automation.list_certificate_hosts().await?,
                };
                let removed = matches!(change, ["remove", _] | ["clear"]);
                print!("{}", describe_certificate_hosts(&hosts, removed));
            }
            ["media", t, ..] => c.emulate_media(&tab(t), media).await?,
            ["run-page-script", t, ..] => {
                let mut value = c
                    .automation()
                    .run_page_script(&tab(t), &script, script_timeout)
                    .await?;
                value.content.text = terminal::escape_json_controls(&value.content.text);
                println!("{}\n{}", value.outcome.as_str(), value.content.marked());
                if value.outcome.is_error() {
                    return Err(Failure::PageScript);
                }
            }
            ["device", t, ..] => c.emulate_device(&tab(t), preset, device).await?,
            ["emulate-network", t, ..] => c.automation().emulate_network(&tab(t), network).await?,
            ["test-setup", t, change @ ..] => {
                let (tab, automation) = (tab(t), c.automation());
                let set = match item {
                    Some(SetupItem::Cookie(_)) => Some("cookie"),
                    Some(SetupItem::LocationPermission(_)) => Some("location permission"),
                    _ => None,
                };
                let setup = match (change, item) {
                    (_, Some(item)) => automation.add_test_setup(&tab, item).await?,
                    (["remove", id], _) => automation.remove_test_setup(&tab, Some(id)).await?,
                    (["clear"], _) => automation.remove_test_setup(&tab, None).await?,
                    _ => automation.list_test_setup(&tab).await?,
                };
                if let Some(set) = set {
                    println!("{set} set in the workspace");
                }
                print!("{}", describe_test_setup(&setup));
            }
            ["request-rules", t, change @ ..] => {
                let (tab, automation) = (tab(t), c.automation());
                let rules = match (change, rule) {
                    (_, Some(rule)) => automation.add_request_rule(&tab, rule).await?,
                    (["remove", id], _) => automation.remove_request_rules(&tab, Some(id)).await?,
                    (["clear"], _) => automation.remove_request_rules(&tab, None).await?,
                    _ => automation.list_request_rules(&tab).await?,
                };
                print!("{}", describe_request_rules(&rules));
            }
            // Only the id on standard output, for a script to keep.
            ["test-sign-in", "save", origins @ ..] => {
                let origins = origins.iter().copied();
                let saved = c.automation().save_test_sign_in(origins).await?;
                println!("{}", saved.id.0);
                eprintln!("saved {}", describe_test_sign_in(&saved));
            }
            ["test-sign-in", "restore", id] => {
                let restored = c.automation().restore_test_sign_in(&sign_in(id)).await?;
                println!("restored {}", describe_test_sign_in(&restored));
            }
            ["test-sign-in", "delete", id] => {
                c.automation().delete_test_sign_in(&sign_in(id)).await?
            }
            ["close", t] => c.close_tab(&tab(t)).await?,
            ["request-human", t, "--resolved"] => c.resolve_human(&tab(t)).await?,
            ["request-human", t, reason, detail @ ..] => {
                let reason = human_reason(reason).expect("checked by valid()");
                let request = c
                    .request_human(&tab(t), reason, detail.first().copied())
                    .await?;
                println!("{request}");
            }
            ["request-site-signin", site] => {
                // The project is the working directory, as for a join.
                let project = clast_browser_sdk::working_project();
                let signin = c
                    .signin()
                    .request_site_signin(site, project.as_deref())
                    .await;
                let signin = signin.map_err(site_signin_error)?;
                println!("{}", describe_site_signin(site, &signin));
            }
            ["fill-login", t, r] => {
                let filled = c
                    .signin()
                    .fill_login(&tab(t), r)
                    .await
                    .map_err(login_fill_error)?;
                println!("{}", describe_login_fill(&filled));
            }
            ["select", t] => c.select_tab(&tab(t)).await?,
            ["receipt", id] => println!("{}", describe_receipt(&c.automation().receipt(id).await?)),
            _ => unreachable!("checked by valid()"),
        }
        Ok(())
    }
    .await;
    if let Some(notice) = c.take_notice() {
        eprintln!("clast-browser: {}", describe_notice(&notice));
    }
    if let Some(identity) = c.last_identity() {
        eprintln!("clast-browser: {identity}");
    }
    if let Some(reason) = c.last_close_reason() {
        eprintln!("clast-browser: close reason {reason}");
    }
    // The action ran and opened a dialog: a result, not a failure.
    if let Err(Failure::Sdk(Error::DialogOpened(dialog))) = &result {
        let kind = format!("{:?}", dialog.kind).to_lowercase();
        println!("dialog_open: {kind}\n{}", dialog.message.marked());
        if let Some(prompt) = &dialog.default_prompt {
            println!("default prompt text:\n{}", prompt.marked());
        }
        return Ok(());
    }
    result?;
    Ok(())
}

fn print_console(log: &clast_browser_sdk::ConsoleLog) {
    if log.messages.is_empty() {
        println!("no console messages");
    }
    for message in &log.messages {
        let level = match message.level {
            Level::Debug => "debug",
            Level::Info => "info",
            Level::Warning => "warning",
            Level::Error => "error",
        };
        if let Some(url) = &message.url {
            println!("{level} from {url}");
        } else {
            println!("{level}");
        }
        println!("{}", message.text.marked());
    }
    if log.missed_events {
        println!("{MISSED_EVENTS}");
    }
}

/// `run`, with the owner token: replays a saved workflow in a workspace.
/// Prints the receipt and fails when a step failed.
async fn replay(endpoint: &Endpoint, args: &[&str]) -> Result<(), Failure> {
    let ["run", name, options @ ..] = args else {
        unreachable!("checked by valid()")
    };
    let o = run_options(options).expect("checked by valid()");
    let engine = if o.session.is_none() {
        workspace_engine_from_env(o.engine)?
    } else {
        None
    };
    endpoint.ensure_service().await?;
    let mut owner = endpoint.journal().await?;
    // Without a session the replay gets a workspace of its own, ended once
    // its receipt is printed.
    let (session, throwaway) = match (o.session, engine) {
        (Some(session), _) => (session, false),
        (None, Some(engine)) => (
            owner
                .create_workspace_on(WorkspaceOptions::new(engine))
                .await?
                .workspace,
            true,
        ),
        (None, None) => (owner.create_workspace().await?.workspace, true),
    };
    let tab = o.tab.map(Tab);
    let ran = owner
        .automation()
        .run_saved(&session, tab.as_ref(), name, o.vars, o.secrets)
        .await;
    let printed = match &ran {
        Ok(report) => receipt(&mut owner, &session, report).await,
        Err(_) => Ok(()),
    };
    if throwaway {
        owner.browser().end_session(&session).await?;
    }
    ran?;
    printed
}

/// Prints a replay's receipt; a failed step is the error, after the
/// snapshot it captured.
async fn receipt(
    owner: &mut Client,
    session: &str,
    report: &WorkflowReport,
) -> Result<(), Failure> {
    let code = |e: &clast_browser_sdk::ErrorBody| {
        let code = serde_json::to_value(e.code).unwrap_or_default();
        format!("{}: {}", code.as_str().unwrap_or("unknown"), e.message)
    };
    if let Some(tab) = &report.tab {
        println!("tab: {tab}");
    }
    println!("passed: {}", report.passed);
    for skipped in &report.skipped {
        println!("skipped: step {}: {}", skipped.step, code(&skipped.error));
    }
    for read in &report.extracted {
        println!("extracted by step {}:\n{}", read.step, read.text.marked());
    }
    if let Some(url) = &report.url {
        println!("url: {url}");
    }
    let Some(failed) = &report.failed else {
        return Ok(());
    };
    if !report.not_executed.is_empty() {
        let steps: Vec<String> = report.not_executed.iter().map(u32::to_string).collect();
        println!("not run: steps {}", steps.join(", "));
    }
    for e in &report.evidence {
        println!("evidence: {:?} {}", e.kind, e.handle);
    }
    // Secrets of the replay are already redacted from it.
    if let Some(handle) = report
        .evidence
        .iter()
        .find(|e| e.kind == EvidenceKind::Snapshot)
        && let Ok(Evidence::Snapshot(snapshot)) = owner
            .automation()
            .session_evidence(session, &handle.handle)
            .await
    {
        println!(
            "snapshot at {}:\n{}",
            snapshot.url,
            snapshot.content.marked()
        );
    }
    Err(Failure::Replay(format!(
        "step {} failed: {}",
        failed.step,
        code(&failed.error)
    )))
}

/// The private test workspace's token. While it waits in line (#628), says
/// on standard error who waits and why.
async fn unattended_token(
    endpoint: &Endpoint,
    key: Option<&str>,
    engine: Option<WorkspaceEngine>,
) -> Result<String, Error> {
    let mut token = std::pin::pin!(endpoint.unattended_token(key, engine));
    let mut said = String::new();
    loop {
        let look = async {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            endpoint.waiting_sessions().await.unwrap_or_default()
        };
        tokio::select! {
            token = &mut token => return token,
            waiting = look => {
                let Some(first) = waiting.first().filter(|w| !w.reason.is_empty()) else {
                    continue;
                };
                // Said again for another reason, not for each new figure.
                let reason = first.reason.replace(|c: char| c.is_ascii_digit(), "");
                if reason != said {
                    eprintln!(
                        "clast-browser: waiting for a session; requests in line: {}, the first held back by {}",
                        waiting.len(),
                        first.reason
                    );
                    said = reason;
                }
            }
        }
    }
}

/// `app show|set|reset`: the program the service opens as the visible
/// browser (#532). Running `set` is the person's choice of it.
async fn browser_app(endpoint: &Endpoint, args: &[&str]) -> Result<(), Failure> {
    let mut owner = endpoint.for_person().await?;
    match args {
        ["app", "set", "--socket", socket, program, args @ ..] => {
            let absolute = |path: &str| std::path::absolute(path).map_err(file_error(path));
            let app = BrowserApp {
                program: absolute(program)?,
                args: args.iter().map(|a| (*a).to_owned()).collect(),
                socket: absolute(socket)?,
            };
            owner.browser().set_app(Some(app.clone())).await?;
            eprintln!(
                "clast-browser: {} is the visible browser now; it also hosts new WebKit workspaces",
                app.program.display()
            );
        }
        ["app", "reset"] => {
            owner.browser().set_app(None).await?;
            eprintln!("clast-browser: Clast Browser is the visible browser again");
        }
        _ => match owner.browser().app().await? {
            Some(app) => {
                println!("program\t{}", app.program.display());
                for arg in app.args {
                    println!("arg\t{}", arg.escape_debug());
                }
                println!("socket\t{}", app.socket.display());
            }
            None => println!("Clast Browser (default)"),
        },
    }
    Ok(())
}

/// Session commands use the owner token.
async fn sessions(endpoint: &Endpoint, args: &[&str]) -> Result<(), Failure> {
    match args {
        ["sessions", "tabs", id] => {
            for t in endpoint.session_tabs(id).await? {
                println!(
                    "{}\t{}\t{}{}",
                    t.tab.0,
                    t.url.escape_debug(),
                    t.title.marked().escape_debug(),
                    if t.crashed { "\tcrashed" } else { "" }
                );
            }
        }
        ["sessions", "waiting"] => {
            for w in endpoint.waiting_sessions().await? {
                println!("{}\t{}", w.since_ms, w.reason);
            }
        }
        ["sessions", "end", id] => endpoint.end_session(id).await?,
        ["sessions", "end", id, "--delete-space"] => endpoint.delete_space(id).await?,
        ["sessions", "cancel-end", id] => endpoint.cancel_end(id).await?,
        ["sessions", "revive", id] => endpoint.revive_session(id).await?,
        [
            "sessions",
            "grant",
            id,
            name,
            "--role",
            role @ ("feature" | "app"),
        ] => {
            let role = if *role == "app" {
                JoinRole::App
            } else {
                JoinRole::Feature
            };
            let mut owner = endpoint.for_person().await?;
            let grant = owner.browser().issue_grant(id, name, role);
            println!("{}", grant.await?.token);
        }
        ["sessions", "grants", id] => {
            let mut owner = endpoint.for_person().await?;
            for g in owner.browser().grants(Some(id)).await? {
                let role = match g.role {
                    JoinRole::Agent => "agent",
                    JoinRole::Feature => "feature",
                    JoinRole::App => "app",
                    JoinRole::Tab => "tab",
                    JoinRole::Unknown => "unknown",
                };
                println!("{}\t{role}\t{}", g.grant, g.name.escape_debug());
            }
        }
        ["sessions", "revoke", id, grant] => {
            let mut owner = endpoint.for_person().await?;
            owner.browser().revoke_grant(Some(id), grant).await?;
        }
        _ => {
            let time = |ms: Option<u64>| ms.map_or("-".to_owned(), |ms| ms.to_string());
            for s in endpoint.list_sessions().await? {
                let state = match s.state {
                    SessionState::Active => "active",
                    SessionState::Settled => "settled",
                    SessionState::Ending => "ending",
                };
                let provenance = match s.provenance {
                    Provenance::McpAuto => "mcp_auto",
                    Provenance::Explicit => "explicit",
                };
                let (agents, tabs) = (s.agents, s.tabs);
                let (created, last) = (time(Some(s.created_ms)), time(s.last_call_ms));
                let (glyph, color) = s.identity.as_ref().map_or(("-", "-"), |i| {
                    let color = clast_browser_sdk::SESSION_COLORS
                        .get(usize::from(i.color))
                        .map_or("-", |c| c.0);
                    (i.glyph.as_str(), color)
                });
                let reported = s.agent.as_ref().map(|a| &a.reported);
                let worktree = reported.and_then(|r| r.worktree.as_deref()).unwrap_or("-");
                let branch = reported.and_then(|r| r.branch.as_deref()).unwrap_or("-");
                let needs = if s.human_requests.is_empty() {
                    "-".to_owned()
                } else {
                    let reason = |r: HumanReason| match r {
                        HumanReason::Login => "login",
                        HumanReason::Captcha => "captcha",
                        HumanReason::Confirm => "confirm",
                        HumanReason::Other => "other",
                        HumanReason::Unknown => "unknown",
                    };
                    let each = s.human_requests.iter();
                    let each = each.map(|r| format!("{}:{}", r.tab, reason(r.reason)));
                    each.collect::<Vec<_>>().join(",")
                };
                println!(
                    "{}\t{state}\t{provenance}\t{agents}\t{tabs}\t{created}\t{last}\t{glyph}\t{color}\t{worktree}\t{branch}\t{needs}",
                    s.id
                );
            }
        }
    }
    Ok(())
}

fn explain_stats(stats: &clast_browser_sdk::Stats) {
    eprintln!(
        "clast-browser: estimates over about 1 s, 100% CPU per core. Tabs can share a renderer, so its JS heap is separate and per-tab CPU and RAM are unavailable."
    );
    if let Some(service) = &stats.service {
        let processes: std::collections::BTreeMap<_, _> =
            stats.measured_processes().map(|p| (p.pid, p)).collect();
        eprintln!("service PID {} · {}", service.pid, process_cost([service]));
        eprintln!(
            "measured total (service and reported engines, excludes shell) · {}",
            process_cost(processes.values().copied())
        );
        for session in &stats.sessions {
            if !session.process_ids.is_empty() {
                let rows = session
                    .process_ids
                    .iter()
                    .filter_map(|pid| processes.get(pid).copied());
                eprintln!(
                    "{} exclusive processes · {}",
                    session.id,
                    process_cost(rows)
                );
            }
        }
    }
    for note in &stats.coverage_notes {
        eprintln!("{note}");
    }
}

fn process_cost<'a>(rows: impl IntoIterator<Item = &'a clast_browser_sdk::ProcessStats>) -> String {
    let (cpu, memory) = clast_browser_sdk::ProcessStats::totals(rows);
    format!(
        "CPU {}, memory {}",
        cpu.map_or_else(|| "unavailable".into(), |v| format!("{v:.1}%")),
        memory.map_or_else(|| "unavailable".into(), |v| format!("{v} bytes"))
    )
}

/// `stats` as tab-separated rows, bytes and percents unformatted, `-` for a
/// value the engine does not report: each browser process, the browser's
/// total, then each session and its tabs.
fn stats_table(stats: &clast_browser_sdk::Stats) -> String {
    use std::fmt::Write as _;
    let or_dash = |v: Option<String>| v.unwrap_or_else(|| "-".to_owned());
    let bytes = |b: Option<u64>| or_dash(b.map(|b| b.to_string()));
    let percent = |p: Option<f64>| or_dash(p.map(|p| format!("{p:.1}")));
    let mut out = String::new();
    match &stats.browser {
        None if stats.firefox_processes.is_empty()
            && !stats
                .sessions
                .iter()
                .any(|s| s.tabs.iter().flatten().any(|t| t.loaded)) =>
        {
            out.push_str("browser\tasleep\n")
        }
        None => {}
        Some(b) => {
            let processes = b.processes.as_deref();
            for p in processes.unwrap_or_default() {
                let (cpu, memory) = (percent(p.cpu_percent), bytes(p.memory_bytes));
                let _ = writeln!(out, "process\t{}\t{}\t{cpu}\t{memory}", p.pid, p.kind);
            }
            let (cpu, memory) =
                clast_browser_sdk::ProcessStats::totals(processes.unwrap_or_default());
            let (cpu, memory) = (percent(cpu), bytes(memory));
            let _ = writeln!(out, "browser\t{}\t{cpu}\t{memory}", b.engine);
        }
    }
    for p in &stats.firefox_processes {
        let (cpu, memory) = (percent(p.cpu_percent), bytes(p.memory_bytes));
        let _ = writeln!(
            out,
            "process\t{}\tfirefox-{}\t{cpu}\t{memory}",
            p.pid, p.kind
        );
    }
    if !stats.firefox_processes.is_empty() {
        out.push_str("firefox\tpartial\tper-tab costs unavailable\n");
    }
    for s in &stats.sessions {
        let Some(tabs) = &s.tabs else {
            let _ = writeln!(out, "session\t{}\t-\t-\t-", s.id);
            continue;
        };
        let loaded = tabs.iter().filter(|t| t.loaded).count();
        let heap = bytes(s.js_heap_used_bytes);
        let _ = writeln!(out, "session\t{}\t{loaded}\t{}\t{heap}", s.id, tabs.len());
        for t in tabs {
            let state = if t.loaded { "loaded" } else { "unloaded" };
            let (used, total) = (bytes(t.js_heap_used_bytes), bytes(t.js_heap_total_bytes));
            let _ = writeln!(out, "tab\t{}\t{}\t{state}\t{used}\t{total}", s.id, t.tab);
        }
    }
    out
}

/// `journal list|show`, with the owner token.
async fn journal(endpoint: &Endpoint, args: &[&str]) -> Result<(), Failure> {
    let mut owner = endpoint.journal().await?;
    if let ["journal", "save", session, options @ ..] = args {
        let o = save_options(options).expect("checked by valid()");
        let saved = owner
            .automation()
            .journal_save(session, o.from, o.to, o.name, o.force)
            .await?;
        println!("{}", saved.path);
        println!("steps\t{}", saved.steps);
        for name in &saved.variables {
            println!("variable\t{name}");
            if name.starts_with("url_") {
                eprintln!("clast-browser: pass --var {name}=https://... when running it");
            }
        }
        for name in &saved.secrets {
            println!("secret\t{name}");
        }
        return Ok(());
    }
    let json = args.last() == Some(&"--json");
    if args[1] == "list" {
        let days = owner.automation().journal_list().await?;
        if json {
            let days = serde_json::to_string(&days).expect("journal days serialize");
            terminal::write(&(days + "\n"));
        } else {
            for day in days {
                println!("{}\t{}\t{}", day.session, day.day, day.events);
            }
        }
        return Ok(());
    }

    let mut cursor = None;
    let mut first = true;
    // The rest of a long journal is not worth asking for once nobody reads it.
    while !terminal::closed() {
        let (events, next) = owner.automation().journal_show(args[2], cursor).await?;
        if json && first {
            print!("[");
        }
        for e in events {
            if json {
                let separator = if first { "" } else { "," };
                let event = serde_json::to_string(&e).expect("journal event serializes");
                terminal::write(&format!("{separator}{event}\n"));
            } else {
                print!(
                    "{}\t{}\t{}\tdone\t{}ms",
                    e.at,
                    e.tab.as_deref().unwrap_or("-"),
                    e.op,
                    e.duration_ms
                );
                if let Some(agent) = e.agent {
                    print!("\tagent={:?}\tgrant={}", agent.name, agent.grant);
                }
                if let Some(action) = e.action {
                    print!("\taction={action:?}");
                }
                if let Some(url) = e.url {
                    print!("\turl={url:?}");
                }
                if let Some(value) = e.value {
                    print!("\t{value}");
                }
                for (label, value) in [("key", e.key), ("option", e.option)] {
                    if let Some(value) = value {
                        print!("\t{label}={value:?}");
                    }
                }
                if let Some(count) = e.file_count {
                    print!("\tfiles={count}");
                }
                print_target(e.target);
                println!();
                for step in e.steps.into_iter().flatten() {
                    print!("  {}", step.step);
                    if let Some(value) = step.value {
                        print!("\t{value}");
                    }
                    for (label, value) in [("key", step.key), ("option", step.option)] {
                        if let Some(value) = value {
                            print!("\t{label}={value:?}");
                        }
                    }
                    if let Some(until) = step.until {
                        print!("\tuntil={}", until.kind);
                        if let Some(text) = until.text {
                            print!("={text:?}");
                        }
                    }
                    print_target(step.target);
                    println!();
                }
            }
            first = false;
        }
        match next {
            Some(next) => cursor = Some(next),
            None => break,
        }
    }
    if json {
        println!("]");
    }
    Ok(())
}

fn print_target(target: Option<clast_browser_sdk::JournalTarget>) {
    if let Some(target) = target {
        for (label, value) in [
            ("role", target.role),
            ("name", target.name),
            ("css", target.css),
        ] {
            if let Some(value) = value {
                print!("\t{label}={value:?}");
            }
        }
    }
}

/// `config list|get|set`. `list` and `get` ask the running service, which
/// knows its flags and variables; with none running they show the file
/// and the defaults. `set` writes the file.
async fn config(endpoint: &Endpoint, args: &[&str]) -> Result<(), Failure> {
    let failed = |e: &dyn std::fmt::Display| Failure::Config(e.to_string());
    let state_dir = endpoint
        .state_dir
        .as_deref()
        .ok_or_else(|| Failure::Config("set CLAST_BROWSER_STATE_DIR or HOME".into()));
    if let ["config", "set", key, value] = args {
        settings::set(state_dir?, key, value).map_err(|e| failed(&e))?;
        let when = match settings::Key::from_name(key) {
            Some(settings::Key::CursorRefActions) => "the next hosted ref action",
            Some(settings::Key::WatchFps | settings::Key::DriveFps) => "the next watch",
            Some(settings::Key::AgentOpen | settings::Key::AutoAllowJoin) => {
                "the next agent that joins"
            }
            Some(settings::Key::UpdateAgents) => "the next app start",
            Some(settings::Key::AgentEngine) => "the next agent workspace",
            Some(settings::Key::PersonalEngine) => "the next personal tab",
            _ => "the next clast-browserd start",
        };
        println!("{key} = {value}; takes effect on {when}");
        return Ok(());
    }
    if let ["config", "get", key] = args
        && settings::Key::from_name(key).is_none()
    {
        return Err(Failure::Config(format!(
            "config_invalid: {key}: unknown key"
        )));
    }
    let shown = if clast_browser_os::local::answers(&endpoint.socket) {
        endpoint.settings().await?
    } else {
        let file = settings::File::read(state_dir?).map_err(|e| failed(&e))?;
        eprintln!(
            "clast-browser: no service at {}; showing the file and defaults",
            endpoint.socket.display()
        );
        settings::from_file(&file)
    };
    for s in shown {
        match args {
            ["config", "list"] => println!("{}\t{}\t{}", s.key, s.value, s.source.as_str()),
            ["config", "get", key] if s.key == *key => {
                println!("{}\t{}", s.value, s.source.as_str());
            }
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clast_browser_sdk::Viewport;

    /// #612: `viewport` takes a preset, `WxH[@S]` or `reset`.
    #[test]
    fn viewport_takes_a_preset_a_size_or_reset() {
        assert_eq!(
            clast_browser_sdk::parse_viewport("phone"),
            Ok(Some(Viewport::new(393, 852, 3.0)))
        );
        assert_eq!(
            clast_browser_sdk::parse_viewport("500x400"),
            Ok(Some(Viewport::new(500, 400, 1.0)))
        );
        assert_eq!(
            clast_browser_sdk::parse_viewport("412x915@2.625"),
            Ok(Some(Viewport::new(412, 915, 2.625)))
        );
        assert_eq!(clast_browser_sdk::parse_viewport("reset"), Ok(None));
        for bad in ["watch", "500x", "x400", "500x400@", "500x400@5", "0x10"] {
            assert!(clast_browser_sdk::parse_viewport(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn device_takes_a_preset_and_overrides() {
        use clast_browser_sdk::{Touch, UserAgent};

        let on = DeviceEmulation {
            touch: Some(Touch::On),
            user_agent: None,
        };
        assert_eq!(device_options(&["--touch", "on"]).unwrap(), (None, on));
        assert_eq!(
            device_options(&["phone", "--user-agent", "default"]).unwrap(),
            (
                Some("phone"),
                DeviceEmulation {
                    touch: None,
                    user_agent: Some(UserAgent::Default),
                }
            )
        );
        for bad in [
            &[][..],
            &["watch"],
            &["phone", "tablet"],
            &["--touch"],
            &["--touch", "off"],
            &["--user-agent", "Custom/1.0"],
            &["--touch", "on", "--touch", "default"],
        ] {
            assert!(device_options(bad).is_err(), "{bad:?}");
        }
        let args = ["device", "t1", "phone"];
        assert!(valid(&args));
        assert!(takes_action(&args));
    }

    #[test]
    fn emulate_network_takes_a_state_and_the_limits_of_a_slow_one() {
        let slow = network_conditions("slow", &["--upload-kbps", "50", "--latency-ms", "400"]);
        let slow = slow.unwrap();
        assert_eq!(slow.state, NetworkState::Slow);
        let limits = [slow.latency_ms, slow.download_kbps, slow.upload_kbps];
        assert_eq!(limits, [Some(400), None, Some(50)]);
        assert!(network_conditions("online", &[]).unwrap().is_online());
        for (state, options) in [
            ("fast", &[][..]),
            ("slow", &[]),
            ("slow", &["--latency-ms"]),
            ("slow", &["--latency-ms", "-1"]),
            ("slow", &["--latency-ms", "1.5"]),
            ("slow", &["--download-kbps", "0"]),
            ("slow", &["--latency-ms", "5", "--latency-ms", "6"]),
            ("slow", &["--jitter", "5"]),
            ("offline", &["--latency-ms", "5"]),
        ] {
            assert!(network_conditions(state, options).is_err(), "{options:?}");
        }
        let args = ["emulate-network", "t1", "offline"];
        assert!(valid(&args));
        assert!(takes_action(&args));
    }

    #[test]
    fn media_takes_one_or_both_preferences() {
        use clast_browser_sdk::{ColorScheme, ReducedMotion};

        assert_eq!(
            media_options(&["--color-scheme", "default"]).unwrap(),
            MediaFeatures {
                color_scheme: Some(ColorScheme::Default),
                reduced_motion: None,
            }
        );
        assert_eq!(
            media_options(&[
                "--reduced-motion",
                "no-preference",
                "--color-scheme",
                "dark"
            ])
            .unwrap(),
            MediaFeatures {
                color_scheme: Some(ColorScheme::Dark),
                reduced_motion: Some(ReducedMotion::NoPreference),
            }
        );
        for bad in [
            &[][..],
            &["--color-scheme"],
            &["--color-scheme", "sepia"],
            &["--reduced-motion", "off"],
            &["--media", "print"],
            &["--reduced-motion", "reduce", "--reduced-motion", "default"],
        ] {
            assert!(media_options(bad).is_err(), "{bad:?}");
        }
        let args = ["media", "t1", "--reduced-motion", "default"];
        assert!(valid(&args));
        assert!(takes_action(&args));
    }

    #[test]
    fn only_a_change_of_certificate_hosts_takes_an_action_id() {
        for (args, changes) in [
            (&["certificate-hosts"][..], false),
            (&["certificate-hosts", "add", "localhost"], true),
            (&["certificate-hosts", "remove", "localhost"], true),
            (&["certificate-hosts", "clear"], true),
        ] {
            assert!(valid(args), "{args:?}");
            assert_eq!(takes_action(args), changes, "{args:?}");
        }
        for bad in [
            &["certificate-hosts", "add"][..],
            &["certificate-hosts", "localhost"],
            &["certificate-hosts", "clear", "localhost"],
        ] {
            assert!(!valid(bad), "{bad:?}");
        }
    }

    /// #610: `--unattended` takes an engine, never revealed passwords.
    #[test]
    fn workspace_takes_unattended_with_an_engine() {
        let unattended = WorkspaceArgs {
            unattended: true,
            ..WorkspaceArgs::default()
        };
        assert_eq!(workspace_options(&["--unattended"]), Some(unattended));
        assert_eq!(
            workspace_options(&["--unattended", "--engine", "firefox"]),
            Some(WorkspaceArgs {
                engine: Some("firefox"),
                unattended: true,
                ..WorkspaceArgs::default()
            })
        );
        assert_eq!(
            workspace_options(&["--engine", "chromium", "--show-revealed-passwords"]),
            Some(WorkspaceArgs {
                engine: Some("chromium"),
                show: true,
                ..WorkspaceArgs::default()
            })
        );
        assert_eq!(workspace_options(&[]), Some(WorkspaceArgs::default()));
        for bad in [
            &["--unattended", "--show-revealed-passwords"][..],
            &["--unattended", "--unattended"],
            &["--engine", "gecko", "--unattended"],
            &["--engine"],
        ] {
            assert_eq!(workspace_options(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn run_and_save_options_take_each_flag_once() {
        let run = run_options(&[
            "--session",
            "w1",
            "--tab",
            "t2",
            "--var",
            "value_1=a=b",
            "--var",
            "secret_1=x",
        ])
        .unwrap();
        assert_eq!(run.tab.as_deref(), Some("t2"));
        assert_eq!(run.vars["value_1"], "a=b");
        assert_eq!(run.secrets["secret_1"], SecretValue("x".into()));
        assert_eq!(
            run_options(&["--engine", "chromium"]).unwrap().engine,
            Some(WorkspaceEngine::Chromium)
        );
        for bad in [
            &["--tab", "a", "--tab", "b"][..],
            &["--engine", "auto", "--engine", "chromium"],
            &["--session", "w1", "--engine", "chromium"],
            &["--var", "=x"],
            &["--var", "value_1=1", "--var", "value_1=2"],
        ] {
            assert!(run_options(bad).is_none(), "{bad:?}");
        }
        let save = save_options(&["--name", "n", "--to", "b", "--from", "a", "--force"]).unwrap();
        assert_eq!(
            (save.from, save.to, save.name, save.force),
            ("a", "b", "n", true)
        );
        assert!(save_options(&["--from", "a", "--to", "b"]).is_none());
        assert!(
            save_options(&[
                "--force", "--force", "--from", "a", "--to", "b", "--name", "n"
            ])
            .is_none()
        );
    }

    #[test]
    fn pointer_flags_pick_the_box_and_the_unit() {
        let hover = r#"{"kind":"hover","x":1,"y":2}"#;
        let (gesture, origin, unit, observation) = point(hover, &[]).unwrap();
        assert_eq!(gesture, Gesture::Hover { x: 1.0, y: 2.0 });
        assert_eq!(
            (origin, unit, observation),
            (Origin::Content, Unit::Px, None)
        );
        let (_, origin, unit, _) = point(hover, &["--border"]).unwrap();
        assert_eq!((origin, unit), (Origin::Border, Unit::Px));
        let (_, origin, unit, _) = point(hover, &["--frac"]).unwrap();
        assert_eq!((origin, unit), (Origin::Content, Unit::Frac));
        assert!(point(hover, &["--fraction"]).is_none());
        let (_, _, _, observation) = point(hover, &["--observation", "ob_1", "--frac"]).unwrap();
        assert_eq!(observation.as_deref(), Some("ob_1"));
        assert!(point(hover, &["--observation"]).is_none());
        assert!(point(hover, &["--observation", "a", "--observation", "b"]).is_none());
        // Held gestures need a connection that outlives the call.
        for held in [
            r#"{"kind":"down","x":1,"y":2}"#,
            r#"{"kind":"up","x":1,"y":2}"#,
        ] {
            assert!(point(held, &[]).is_none(), "{held}");
        }
        assert!(point(r#"{"kind":"move","x":1,"y":2}"#, &[]).is_some());
    }
}
