# Clast Browser technical reference

See the [quickstart](../README.md) to install and connect an agent, or the
[feature guide](guide.md) for examples.

A shared browser service for AI agents, by [Clast](https://github.com/clast-dev).
One process per machine runs the pinned Chromium. Clients connect over a local
socket with a token and each get a workspace (a browser context with its own
tabs and cookies); each session's workspace runs in a Chromium process of its
own, on a profile of its own. No client ever gets a raw CDP endpoint.

Licensed under [Apache-2.0](../LICENSE). Bug reports and pull requests are
welcome. See [Contributing](../CONTRIBUTING.md) and
[private vulnerability reporting](../SECURITY.md).

## Quickstart

Build and install the `clast-browser` command from a clone (the pinned Rust
toolchain in `rust-toolchain.toml` installs itself through rustup):

```sh
git clone https://github.com/clast-dev/browser
cd browser
cargo install --locked --path crates/cli
```

Then add the MCP server to your agent:

```sh
claude mcp add browser -- clast-browser mcp   # Claude Code
codex mcp add browser -- clast-browser mcp    # Codex
agy mcp add browser -- clast-browser mcp      # Antigravity
```

The first browser tool call starts the service and downloads the pinned
Chromium. On macOS, new workspaces default to WebKit, which needs the Mac app;
without it, add `--engine chromium` after `mcp` ([engines](#use-it-from-an-agent)).
Prebuilt Linux builds and the Mac app are on the
[releases page](https://github.com/clast-dev/browser/releases). Run the
commands in this reference from the repository root.

## Crates

| Crate                    | Role                                                                                                       |
| ------------------------ | ---------------------------------------------------------------------------------------------------------- |
| `crates/protocol`        | Socket messages: `hello` with a token, then one response per request, or events after `subscribe`.         |
| `crates/engine`          | The portable engine trait over browser contexts and capability declarations.                              |
| `crates/engine-fake`     | In-memory engine for tests.                                                                              |
| `crates/engine-chromium` | Pinned `chrome-headless-shell`: download and SHA-256 check, CDP over a pipe, snapshots and refs.           |
| `crates/engine-firefox`  | Pinned Firefox on Linux: download and SHA-256 check, WebDriver BiDi ([docs](firefox.md)).             |
| `crates/engine-webkit`   | Standalone macOS engine backed by `WKWebView`.                                                             |
| `crates/engine-hosted`   | Backend that forwards a workspace's calls to the app hosting its page views (host role, below).            |
| `crates/cursor`          | The agent cursor shown over a hosted page: settings, motion, wgpu renderer ([docs](agent-cursor.md)). |
| `crates/avatar`          | A session's avatar from its seed, silhouette and recipe: rounded rectangles on a 32-unit grid.             |
| `crates/movie`           | Writes QuickTime movies from JPEG or PNG frames for Chromium and the Mac shell.                           |
| `crates/kit`             | A browser UI's logic without its widgets: tabs, page input and popups, address-bar search, saved logins.  |
| `crates/import`          | Reads cookies and saved logins from a Chrome, Arc, Brave or Edge profile, never writing it.                |
| `crates/service`         | `clast-browser serve`: the socket, token grants, one workspace (engine context) per token.                 |
| `crates/sdk`             | The only client of the protocol: a small core plus optional modules, one Cargo feature each (crate docs). |
| `crates/mcp`             | `clast-browser mcp`: MCP server on stdio. Each tool is one SDK call.                                       |
| `crates/cli`             | `clast-browser`: the one binary; runs `serve`, `mcp`, and the same verbs for a shell.                      |

`clast-browserd` and `clast-browser-mcp` still work for one release as the
old names of `clast-browser serve` and `clast-browser mcp`, with a
deprecation note on stderr.

## Run it

```sh
cargo run --bin clast-browser -- serve --socket /tmp/clast-browser.sock --state-dir /tmp/clast-browser
```

The first start downloads the pinned Chromium ([docs/chromium.md](chromium.md))
into the user cache directory. Override the location with `--cache-dir` or
`CLAST_BROWSER_CACHE`; `--chrome PATH` uses another build.
The owner token is in `<state-dir>/owner-token`. An owner connection can
create workspaces, manage [sessions](#sessions), and read the daemon's
[settings](#settings) and [agent audit log](#agent-audit-log).
Each workspace comes with two tokens: `token` for agents and
`host_token` for the person's app, which alone attaches as host, takes tabs
over and admits agents ([Joining by approval](#joining-by-approval)). Set
`CLAST_BROWSER_NO_SANDBOX=1` where the kernel blocks Chromium's sandbox, such as
Ubuntu 24.04 CI runners.

### Starting the service

You rarely start it by hand: the MCP server's first tool call and every
`clast-browser` command except `config` start `clast-browser serve` when nothing
answers on the socket (`Endpoint::ensure_service`). The service keeps
running for other agents when the one that started it ends:

- On Linux it runs as a transient user unit, `clast-browser-<hash of the
state dir>` (`systemd-run --user`), so ending the agent's scope or process
  group does not stop it. Without a user systemd it starts with `setsid`
  and says so in `<state-dir>/service.log`; it then still ends with the
  agent's cgroup.
- On macOS it runs as a launchd user agent from
  `<state-dir>/launchd.plist`, logging to `<state-dir>/service.log`.
- On Windows it runs as a process without a console, logging to
  `<state-dir>/service.log`. It leaves the agent's job object where the job
  allows it, and otherwise ends with that job.
- Two clients starting at once start one service (`<state-dir>/start.lock`).
  A socket file a dead service left behind is replaced.
- The daemon is `CLAST_BROWSERD`, else the client's own binary when it is
  `clast-browser`, so client and service are one build. Otherwise, for the
  old `clast-browser-mcp`, it is `clast-browserd` next to the client, else
  `clast-browser` next to it, else `clast-browser` on `PATH`, else
  `clast-browserd` on `PATH`. It starts as `clast-browser serve`, whatever
  its file is called; only a name that starts with `clast-browserd` gets the
  flags alone. `CLAST_BROWSER_AUTOSTART=off` turns starting off. A client
  with no state dir (only `CLAST_BROWSER_SOCKET` and a token) never starts
  one.
- A `clast-browser` that is missing, too old to have `serve`, does not run on
  this machine or speaks another protocol fails with an error that names the
  file and the fix (`Error::Binary` in the SDK). To choose one, set
  `CLAST_BROWSERD`, or call `Endpoint::ensure_service_with` with its path.
  A running service that can serve the client is kept instead.
- Before connecting, a client asks the socket for the service's protocol
  range and build. A service of another build that holds no session is
  stopped and replaced. One with sessions, active or settled (but for a
  settled [own space](#a-projects-own-space), which is kept), keeps running:
  the client uses it while their protocols overlap, and otherwise fails
  with `service_outdated` naming the sessions. A service that speaks a
  newer protocol, or is a newer build, than the client is never replaced by
  it. Builds are compared by the time their binaries were built. A script,
  such as the npm package's, counts as the `clast-browser` beside it; without
  one there, it replaces no service that can serve the client.
- An app restarts the service under its own hosted workspace with
  `Endpoint::stop_service` and then starts it again: the stop carries the
  app's host token, so that one workspace does not keep the service running
  and ends with it. Any other session, and any agent that joined that
  workspace and still holds its grant, refuses it (`service_busy`, naming
  them).
- The service exits on its own after `service.exit_idle_after` (default
  30 minutes, `off` never) with no session and no connected client.
- A service that is told to stop, by a client, SIGTERM or Ctrl-C, waits about
  15 seconds at most for its browsers, however many sessions it has. It closes
  them at the same time: running downloads get up to 5 seconds to clean up,
  then Chromium gets up to 10 seconds to write its profile and quit before it
  is killed. A Chromium that is still starting is killed at once.

#### Installed: the OS starts it

`clast-browser install-service` hands the socket to the operating system,
which starts `clast-browser serve` on the first connection and keeps the
socket when the service exits idle, so the next connection starts it
again. No client has to start it, and clients find it already answering.

- macOS: a LaunchAgent, `~/Library/LaunchAgents/dev.clast.browser.socket.clast-browser-<hash>.plist`
  (the hash is of the state dir and the socket),
  whose `Sockets` entry is the socket (mode 0600). It loads at login too.
  It logs to `<state-dir>/service.log`.
- Linux: `~/.config/systemd/user/clast-browser-<hash>.socket` and
  `.service` (`Accept=no`), enabled with `sockets.target`. Logs:
  `journalctl --user -u clast-browser-<hash>`.
- Windows: not available. Clients start the service there.
- The units start the binary `install-service` resolved (the same one a
  client would start), with the state dir and socket of the environment it
  ran in, and the `CLAST_BROWSER_*` variables a started service gets.
  It prints the files it wrote, after checking a connection starts it.
- On Linux, systemd drops the connections still waiting when the service
  ends (`FlushPending=yes`), so a service that cannot start is started once
  per connection. Clients connect again. This needs systemd 247 and units
  from a current build; with older units, run `install-service` again.
- When the installed binary is missing or does not run, clients name it. On
  Linux, put it back, and the next connection starts the service. systemd
  before 255 closes the socket after 20 failed starts within 2 seconds; then
  run `install-service` again.
- Installing over a running service stops it first; while that service
  holds sessions it refuses (`service_busy`) and names them. Reinstall
  after moving the binary.
- `clast-browser uninstall-service` stops the service, removes the units
  and leaves the state dir. It refuses while the service holds sessions.
- With units installed, clients compare the running service with the
  installed binary, not with the one they would start, since the OS only
  ever starts that one. Updating the installed binary in place replaces an
  unused service on the next call.
- Uninstalling holds the service's one-instance lock (`<state-dir>/lock`)
  from the stop until the units are unloaded, so a service the OS starts
  meanwhile exits before it accepts a connection.
- Without the units, the clients' own start above stays the fallback.

Limits:

- One daemon per state directory. A second start on the same state directory
  or a live socket exits without touching the running daemon.
- A peer must send `hello` within 5 s, in at most 8 KiB. At most 64 peers may
  be unauthenticated at once.
- `--window-size WxH` sets the viewport of new Chromium tabs, and
  `WxH@SCALE` also its pixels per CSS pixel (`1280x720@2`). Unset, it is the
  largest 16:9 area of the main screen at that screen's density, read when the
  service starts, or 1280x720 without a screen.
- Each browser call has a deadline (`CLAST_BROWSER_CDP_TIMEOUT_MS`, default
  30 s). A page stuck in script fails with `timeout` instead of hanging its
  client. In Chromium, `navigate`, back, forward, reload and a person's
  address free such a page: if it does not answer for a second, the script
  that runs is ended before the tab leaves. That holds also when the answer
  turns out to be a download or no page, and the tab stays where it is.
- A tab no call has used for 60 seconds is frozen (`--freeze-after 30s`, or
  `off`): its page stops running timers, animation frames and scripts, so
  an idle tab stops using CPU, but it keeps its page state. The next call
  that needs the page wakes it first, with no notice. A Firefox page is
  hidden instead and still runs a little (`docs/firefox.md`). A session where a
  person controls a tab, a tab is recorded, the agent waits for the person
  or a workflow runs keeps its tabs awake; so does a tab being traced or
  picked from, or one with keys held down or a dialog open.
- A tab no call has used for 10 minutes is unloaded to free its memory
  (`--unload-idle-after 90s`, or `off`). A tab that got input since its
  last navigation (a click, typing, a key, an upload) is never unloaded by
  this timer; only the opt-in `--max-loaded-tabs` cap can unload it. It stays listed with its last URL
  and title, and keeps its recorded console and network entries. The next
  call that needs the page loads it again (blank before a navigation) and
  its response carries a `reloaded` notice (`Client::take_notice`): form
  input, scroll, script state and history are gone, and refs from before
  are stale. Its top-level sessionStorage is written back before the page's
  scripts run. Response bodies from before the unload are gone with the page.
- `--max-loaded-tabs N` caps each workspace at N loaded tabs (no cap by
  default). Opening a tab, or reloading an unloaded one, past the cap first
  unloads the workspace's least recently used tab that no call is using, as
  idle unloading does. When every loaded tab stays in use for half a second,
  the call fails with `over_budget`. `Client::usage` reports loaded and
  unloaded tabs and the cap. The cap counts tabs, not bytes: an unloaded tab
  holds no page in the browser, while the memory of a loaded one depends on
  its page.
- The daemon starts without Chromium and answers at once. The first call
  that needs a page starts it; sessions, settings, and a new workspace's
  tabs and usage never do. When Chromium is not installed yet, that call
  starts the download in the background, and calls that need the browser
  answer `browser_installing` with the progress until it is done. A failed
  download answers `browser_install_failed` with the reason once, and the
  next call downloads again.
- Each session's Chromium starts with its first call that needs a page and
  sleeps once none of its tabs has been loaded for 2 minutes
  (`--engine-sleep-after 10m`, or `off`) and no call is running: idle tabs
  unload after `--unload-idle-after`, and a tab that got input is never
  unloaded by that timer, so it keeps that Chromium awake. Sleeping loses
  no tab: each keeps its id, URL and title, and its next call starts
  Chromium again, loads it and says so (`reloaded`). The session keeps its
  site data, so it stays signed in: cookies (session and partitioned ones
  included), localStorage (that of embedded third-party frames included),
  IndexedDB and Cache Storage stay in its profile under
  `<state-dir>/chromium-profiles/`, readable by you only; session cookies
  and each unloaded tab's sessionStorage, which Chromium drops when its page
  or process ends, stay in the service's memory until the page loads again.
  The profile is deleted when the session ends, and at the daemon's next
  start if it exited without ending it; only that of
  [the person's own tabs](#a-workspace-for-the-persons-own-tabs) stays. History, console and network logs
  and refs are gone. The sleep itself is not announced. Every idle timer
  (tab unloading, this sleep, sessions settling) counts only time the
  machine was awake: a laptop that slept for an hour wakes with its clocks
  where they were.
- If a session's Chromium crashes, its workspace hears of it once as
  `browser_crashed`: from a call in flight at the crash, or else from its
  next call, which does not run. The call after that runs in a new browser
  on an empty profile: the workspace keeps its token but gets a fresh
  context, so its tabs, cookies and storage are gone. Only
  [the person's own tabs](#a-workspace-for-the-persons-own-tabs) keep their
  profile. Tabs in the new
  browser get ids like `t1@1`, which never repeat an old one. Other
  sessions' browsers are not affected.
- If only the page of a Chromium or Firefox tab crashes, the tab stays. Calls
  that need the page, also one running at the crash, fail at once with
  `page_crashed`, and the tab's info and the tab list say `crashed` until a
  navigation or a reload gives the tab a page again. In Firefox only a person
  can reload; an agent navigates. A popup and its opener can share a process and
  then crash together.

### From another machine

`clast-browser bridge` carries one connection to this machine's service over
its standard input and output. A client on another machine starts it through
`ssh`, so it needs no open port:

```sh
ssh -T user@server clast-browser bridge --silence-limit 30
```

It is for programs. What passes is the service's own protocol, one connection
per command, and errors go to standard error.

- It reaches the service that commands of that login use, with its
  `CLAST_BROWSER_STATE_DIR` and `CLAST_BROWSER_SOCKET`, and starts it as they
  do ([Starting the service](#starting-the-service)).
- A `hello` with an empty token gets the owner token here, so the other end
  acts as the owner and the token stays on this machine. Any other first
  message passes unchanged. A login that can run commands as this user can
  read that token's file anyway. An SSH key limited to this one command still
  makes its holder the owner of the service, with every session in it.
- It ends when either side ends. The service then gives a tab the person
  drove back to its agent.
- A network can fail without closing anything. With `--silence-limit`,
  hearing nothing from the other end for that many seconds ends the
  connection too, with exit code 1. The other end has to send a request more
  often than that. A protocol 3 watch cannot, since any message ends it.

- Pictures of a watch are large, and SSH takes in megabytes of them before a
  slow line has sent any. With `--newest-picture`, for protocol 4, only the
  newest picture of each watch is kept while 256 KiB or more of earlier ones
  have not arrived. The other end has to send the line `{"type":"seen"}` for
  each picture it received. Replies pass the pictures that wait.

In the SDK it is `Endpoint::bridge` (feature `browser`), for any pair of byte
streams. `RemoteEndpoint` is the other end: it runs `ssh` and lists, watches
and drives as `Endpoint` does.

```rust
use clast_browser_sdk::RemoteEndpoint;

let server = RemoteEndpoint::new("user@server")?;
for session in server.list_sessions().await? {
    println!("{}: {} tabs", session.id, session.tabs);
}
```

- It uses the person's SSH configuration, keys and host key checks, but no
  terminal and none of the forwardings. It never asks for a password, a
  passphrase or an unknown host key: sign in once with `ssh` first. It does
  not join a connection you share between `ssh` commands. For a login that
  needs a second factor, `with_ssh` can name one (`-oControlPath=...`), which
  then stays open as long as this one. A `Host` meant for tunnels, with
  `StdinNull` or `SessionType none`, does not work. The way through a jump
  host is all as you configured it for that host, sharing included.
- `clast-browser` has to be on the `PATH` of a command run over SSH, which is
  often shorter than that of a terminal. `with_browser` names another path. On
  a Windows server that runs PowerShell for SSH, it must have no spaces.
- `login` says which login `ssh` would use there, from the configuration alone.
- Calls and watches share one connection. Each `driver` has its own, and the
  tab goes back to its agent when that closes.
- Session ids are unique within one service, and a restarted one gives them out
  again. `for_session` with a session's id and `created_ms` checks each
  connection for that session, and fails with `UnknownSession` without it.
  `LocalEndpoint` does the same for the service on this computer. There the
  time can be `None`: the first connection then finds it out for the later ones.
- Both ends give up after 30 seconds without a word from the other. The next
  call connects again.
- `Error::Remote` says what is missing: `ssh` did not reach the server
  (`Ssh`), the sign-in was refused or did not finish within a minute
  (`SignIn`), the server has no `clast-browser`, one from before `bridge` or `--newest-picture`, or a
  service that shares no protocol with this SDK. The SDK never starts, stops
  or replaces a service there. The bridge does what every command there does.

The app keeps the servers you add in `<state-dir>/shell-servers.json`. It
asks each for its sessions every 5 seconds, and one that fails less often, up
to once a minute. After a sign-in that failed it waits 30 minutes, unless you
choose **Try again**, open the list or connect with a tab you watch there. It
has one connection per server for all windows, and one more while you control a
tab. It never hosts a workspace or your profile there.

### Settings

Set these options in `<state-dir>/settings.toml`, which the daemon reads
at start:

```toml
[tabs]
freeze_after = "30s"      # --freeze-after, CLAST_BROWSER_FREEZE_AFTER; "off" never
unload_idle_after = "90s" # --unload-idle-after, CLAST_BROWSER_UNLOAD_IDLE_AFTER
engine_sleep_after = "off"   # --engine-sleep-after, CLAST_BROWSER_ENGINE_SLEEP_AFTER
max_loaded = 4            # --max-loaded-tabs, CLAST_BROWSER_MAX_LOADED_TABS; "off" for no cap

[sessions]
engine = "automatic"      # new agent workspaces only, also accepts "webkit", "chromium" or "firefox"
settle_after = "60m"      # --session-settle-after, CLAST_BROWSER_SESSION_SETTLE_AFTER; "off" never
keep_settled = "24h"      # --session-keep-settled, CLAST_BROWSER_SESSION_KEEP_SETTLED; 1h to 30d
max_active = "off"        # --max-sessions, CLAST_BROWSER_MAX_SESSIONS; a whole number, see "Limits on sessions and memory"
max_memory = "off"        # --max-memory, CLAST_BROWSER_MAX_MEMORY; bytes, KiB, MiB or GiB
auto_allow_join = "on"    # --auto-allow-join, CLAST_BROWSER_AUTO_ALLOW_JOIN; "off" asks Allow/Deny
update_agents = "on"      # at start, the app updates agents an older build connected; "off" leaves them

[service]
exit_idle_after = "30m"   # --service-exit-idle-after, CLAST_BROWSER_SERVICE_EXIT_IDLE_AFTER; "off" never

[view]
cursor_ref_actions = "on" # "off" shows the cursor only for pointer input
watch_fps = 5             # frames a second a watched tab sends at most; 1 to 30
drive_fps = 60            # the same while the person drives it; 1 to 60
agent_open = "show_inactive" # "notify" or "none": an agent's first visible tab opens no window

[journal]
record = "all"            # --journal-record, CLAST_BROWSER_JOURNAL_RECORD; "off" disables recording
retention = "7d"          # --journal-retention, CLAST_BROWSER_JOURNAL_RETENTION; at least 1m
max_size = "512MiB"       # --journal-max-size, CLAST_BROWSER_JOURNAL_MAX_SIZE; bytes, KiB, MiB or GiB
full_urls = "off"         # --journal-full-urls, CLAST_BROWSER_JOURNAL_FULL_URLS; "on" includes paths and queries

[newtab]
engine = "automatic"      # personal Mac tabs, also accepts "webkit" or "chromium"
scan_ports = "on"         # --scan-ports, CLAST_BROWSER_SCAN_PORTS; "off" skips the scan
port_range = "3000-9999"  # --port-range, CLAST_BROWSER_PORT_RANGE; or a list: "3000-3999, 5173, 8000-8099"

[search]
engine = "google"         # duckduckgo, bing, brave, kagi, ecosia, or an http(s) URL with %s for the query
suggest = "on"            # "off" shows no suggestions

[history]
record_agents = "off"     # "on" also records agent browsing
retention = "90d"         # "off" keeps everything
```

Times are a whole number with `ms`, `s`, `m`, `h` or `d`, or `off`.

A flag wins over its variable, the variable over the file, and the file over
the default. The file's sections are `sessions`, `tabs`, `journal`, `view`,
`newtab`, `service`, `search` and `history`. An unknown section or key, or a bad
value in the file, a flag or a variable, refuses the start with
`config_invalid: KEY: ...`.

On Linux and Windows, **Settings** in the window's sidebar, or Ctrl+,,
changes the keys that work there: idle tabs, the agents' engine, sessions, the
frame rates, the search engines for [your own tabs](guide.md#browse-in-tabs-of-your-own-on-linux-and-windows),
the journal and when the service stops. **Appearance** resizes the
window's own controls. On Linux, **Agents** also connects Claude Code, Codex and
Antigravity, as on a Mac. Settings shows which saved values wait until the
service next starts. While a service with another state directory answers, it shows no
settings and asks for `CLAST_BROWSER_STATE_DIR`: that service would not read
them.

On Mac, choose both defaults in **Settings → Tabs**. Automatic opens personal
tabs in WebKit. File → New WebKit Tab and File → New Chromium Tab override
the choice for one tab. Chromium uses a separate personal profile. Changing
either default leaves existing tabs and workspaces on their current engine.
The search provider stays in **Settings → Search**.

The shell's WebKit New Tab lists portless routes from `~/.portless/routes.json`
(`PORTLESS_ROUTES` overrides the path) and adds listening loopback ports
when scanning is on. Open a new tab to refresh the list.

The shell's address bar opens an address or searches for anything else. In
order, `localhost`, an IP or a dotted host (each with an optional port and
path), then `about:blank`, then anything with a scheme is an address;
`localhost` and IPs open over `http`, other hosts over `https`. An address
that is not a valid http(s) URL or `about:blank` shows an error and goes
nowhere. Any other text is a query for `search.engine`, which the shell reads
at each search, so a change in Settings → Search applies at once.

**Settings → Search** lists the search engines. Add one with a name, a URL
with `%s` for the query, and if you like a keyword and a suggestions URL.
`<keyword> <query>` in the address bar searches that engine, and the offered
keyword works like the prefixes below. Any engine in the list can be the
default, which is stored in `search.engine`. Your engines are in
`search-engines.json` beside `settings.toml`.

When a page you open links to an OpenSearch description, its search is added
to the same list, and is not used until you enable it. The app reads the
description from the page's own origin, without cookies, and accepts only a
search on that origin. Agents' tabs and isolated sessions add none. Clearing
the history removes the engines found in that time that you did not enable.

Matching settings also appear in the address suggestions. Select one to
jump to its row. A switch that applies at once also has an On/Off button
there; one that needs a restart, or that a flag or variable can override,
opens its row instead. The search
field in Settings finds the same rows.

Use `chrome:` (`ch:`) or `webkit:` (`wk:`) to open a new tab in that
engine, with an address or search after the colon. Leave it empty for a
blank tab. Use `settings:` (`set:`) to find only settings. Tab accepts an
offered prefix, or press Space after selecting it with the arrow keys.
Backspace removes the prefix from an empty field. See **Settings → Search**
for the list.

```sh
clast-browser config list                 # key, value, source (flag, env, file, default)
clast-browser config get tabs.max_loaded
clast-browser config set tabs.max_loaded 4
clast-browser config set view.cursor_ref_actions off
```

`list` and `get` ask the running daemon, with the owner token, for the values
it started with. With no daemon running they show the file and the defaults.
`set` checks the value and replaces the file in one rename, keeping its other
keys and comments. A bad value leaves the file as it was. Startup settings
take effect when the daemon next starts. The shell reads
`view.cursor_ref_actions` before each ref action and the service reads
`view.watch_fps` and `view.drive_fps` at each watch. The shell reads
`view.agent_open` when an agent joins or opens its first tab. So `list` and `get`
show their current file values, as they do for the `search` and `history`
keys, which have no flag or variable. See [Agent cursor](agent-cursor.md).

### Limits on sessions and memory

A service can hold back new sessions when the machine is busy. Both limits
are off unless you set them: in `settings.toml`, in **Settings → Sessions**
of the app, as variables in the environment of the process that starts the
service, or as flags of `clast-browser serve`. A service that a client,
launchd or systemd starts reads them from the file. A change applies when the
service next starts.

| Key | Flag | Variable | Value |
| --- | --- | --- | --- |
| `sessions.max_active` | `--max-sessions` | `CLAST_BROWSER_MAX_SESSIONS` | The most sessions at once: a whole number of at least 1, or `off` |
| `sessions.max_memory` | `--max-memory` | `CLAST_BROWSER_MAX_MEMORY` | New sessions start only below this much memory: bytes, or a number with `KiB`, `MiB` or `GiB`, or `off` |

Any other value refuses the start with `config_invalid`, naming the key, the
flag or the variable. An empty variable counts as unset.

- **What counts as a session:** each active workspace the service runs for an
  agent, private test workspaces included, and each `ending` one until its
  browser is gone. A session whose client is gone keeps its place until it
  settles (`sessions.settle_after`) or someone ends it. When the agent of a
  settled session comes back or someone revives it, it runs again even past the
  limit. Windows of the Clast Browser app, the person's own tabs and projects'
  own spaces never count and never wait.
- **What counts as memory:** the service itself, the Chromium processes each
  running browser lists, and Firefox processes the service started. These are
  the processes `stats` totals, measured the same way (`Pss` + `SwapPss` on
  Linux, the physical footprint on macOS). WebKit runs in the Mac app and is
  not counted. A process that reports nothing counts as 0, so the total can
  be too low.
- **Not a reservation:** a new Chromium session has no browser until its first
  call needs one, so several can start before the memory in use rises. Set
  `--max-sessions` as well to bound that. Firefox starts with its session.
- **No reading:** where the system does not report the memory of a process
  (Windows), the service refuses to start with a memory limit, also one in
  `settings.toml`, and names what set it. Set `sessions.max_memory` to `off`
  there. The window's Settings on Windows has no row for it. If a reading
  fails later, no session starts until one succeeds. It fails when a Chromium
  takes more than 5 s to start or close and list its processes.
- **Running sessions** are never ended or unloaded to make room. The
  [cap on loaded tabs](#settings) (`--max-loaded-tabs`) works within each
  session as before.

At a limit, `create_workspace` and `create_private_workspace` answer
`over_budget` and name the limit, such as `sessions running: 2 of at most 2`
or `memory in use: 4210 MiB, and the limit is 4096 MiB`. Reading the memory
of running browsers usually takes about a second, so with `--max-memory` the
answer does too. Resuming a session by its key needs no place.

To wait instead, send `wait_ms` (1 to 3600000), or in the SDK use
`WorkspaceOptions::wait_for_room`. Requests start in the order they came, and
one that does not wait never goes ahead of one already in line. After
`wait_ms` the answer is `over_budget` with the last reason. A client leaves
the line by hanging up or, on a protocol 4 connection, by cancelling the
request. When the service stops, requests in line end at once, with `engine`
or a closed connection. A client that hangs up before the service has written
the answer leaves no session behind, unless it sent a `session_key`. A service
from before these limits ignores `wait_ms` and starts the session.
`list_waiting` (owner only) and the CLI show who waits, first to last:

```sh
clast-browser sessions waiting      # since (Unix milliseconds) and reason
```

Of the MCP server and the CLI, only [unattended runs](#unattended-runs) can wait,
with `CLAST_BROWSER_SESSION_WAIT`. Other runs fail at once.

## Sessions

Every workspace is a session. `list_sessions` (owner only) shows each one's
id, created time, last agent call, connected agents, open tabs, `state` and
provenance: `mcp_auto` for a workspace the MCP server made itself because no
token was configured, else `explicit`. Connected agents are open connections
holding the agent token or an agent's join grant; the person's app and features do not count.

```sh
clast-browser sessions list             # id state provenance agents tabs created last_call glyph color worktree branch needs
clast-browser sessions end w2
clast-browser sessions cancel-end w2
clast-browser sessions revive w2
clast-browser stats                     # what the browser and each session cost
```

`stats` (owner token) prints tab-separated rows: `process pid kind cpu%
memory` for each process each running Chromium lists (not its zygote or
crash handler), `browser engine cpu% memory` for their total (`browser
asleep` while no browser runs), `session id loaded tabs heap` and `tab session tab
loaded|unloaded heap_used heap_total`. Sizes are bytes, `-` where the engine
reports nothing, including a heap not read within 2 s. Values are
estimates. CPU samples overlap and last about one second. The Mac app
samples itself across the full request, including the time to collect the
reply. CPU can exceed 100% when more than one core is busy.
Memory is proportional on Linux (`Pss` + `SwapPss`) and the physical
footprint on macOS (Activity Monitor's "Memory"), and a tab's heap is its renderer's,
which other tabs can share. A hosted WebKit session lists its tabs with their
loaded state and no heap. It never starts the browser
or loads, wakes or uses a tab. `usage` is unchanged.

On standard error, `stats` lists the service cost, the measured total and
any processes exclusive to a workspace. The total counts each PID once
across the service, Chromium process lists and verified Linux Firefox
processes. The app includes its own cost in its gauge. On a Mac, WebKit runs in
the app, but its system processes lack a verified link to the app. Neither
total includes unrelated processes or divides shared work among tabs.
Missing counters and unreported helpers limit these estimates.

Times are Unix milliseconds, `-` for no agent call yet. `end_session` puts
the session in `ending` for 10 s; calls keep working and `cancel_end`
restores it. After that the service closes its tabs and its Chromium, deletes
its Chromium profile, removes its
tokens (agent, host and join grants) and closes its open connections. The
next `hello` with one of those tokens is `unauthorized`, "invalid token". An
unknown id is `unknown_session`; `cancel_end` on a session that is not ending
is `bad_request`.

A session with no connected agent for `sessions.settle_after` (60 min)
becomes `settled`: its tabs that no call used for that long unload (others
follow with the idle unloader), and its cookies and storage stay in the
running browser. It does not settle while a person controls or watches one of
its tabs, one of its tabs is being recorded, or its agent waits for the person. `revive_session` (owner only), or an
agent connecting with its token, makes it `active` again: its tabs load their
last URLs on their next use, still signed in; unsaved form input is lost.
`revive_session` on a session that is not settled is `bad_request`.

### A project's own space

On macOS 14 or later an agent can work in its project's own space instead of the person's
window: a WebKit workspace the Mac app hosts, with its own tabs, cookies and
logins. The agent asks for it (`--mode own-space` for MCP,
`CLAST_BROWSER_MODE=own-space` for MCP and the CLI), or the app answers a join
with it ([Joining by approval](#joining-by-approval)). `sessions list` in the
protocol names the project in `space`.

- One space per project path. Every agent of that project the person lets in
  shares it. It cannot list or act on the window's tabs or another project's
  space, and they cannot act on its tabs.
- It settles like any session, but nothing ends it on its own. Its session
  id, its store's name and its tabs' URLs and titles are kept in `spaces.json`
  in the state directory (mode 0600), so it is still there after its agents
  leave, the app quits or the service restarts. Its tabs then load again by
  URL on their next use; one that fails to load stays and is tried again.
  Cookies without an expiry date last only as long as the app runs, as in any
  browser. A URL that holds a value a secret workflow typed is kept as its
  origin only, or as `about:blank` when the origin holds it too.
- The join grants to it do not survive a service restart: the next agent needs
  the person's approval again, unless `sessions.auto_allow_join` is on. A join
  that setting let in lasts `this_time`: it ends 2 minutes after no connection
  holds it, or after 24 hours.
- A settled space does not keep the service running, so an update can replace
  the service under it.
- `revive_session` also hands it to the app when the app that hosted it quit.
- Only a delete removes it: `end_session{id, delete_space: true}` (SDK:
  `Browser::delete_space`, CLI: `clast-browser sessions end ID --delete-space`),
  which a client sends after the person agreed. Without `delete_space` the
  call is `bad_request` and says what would be lost. `cancel_end` still works
  for 10 s. The app then removes the store; with no app running, the next one
  to start does.

### Watching a tab

`watch` (`Watch::open`) lets the owner or the session's app grant open a live view of
one tab of a headless session: the same tab, nothing copied, and the agent
keeps working in it. After the reply the service sends the tab's viewport as
`frame` messages (a PNG, its page revision, the viewport's size in CSS
pixels and the tab's `url`), at most `view.watch_fps` (5) a second and only
when the page or its address changed since the last frame, so a still page
sends nothing. While the
person drives the tab ([Takeover](#takeover)), frames are Chromium's frame
stream instead: JPEGs, at most `view.drive_fps` (60) a second. They pause
while an agent takes a screenshot of an element or of the full page, since
Chromium would show the part of the page that moves for it. During element
recording, the watch uses full viewport PNGs at `view.watch_fps` so a crop
cannot replace the page you control. While you drag, recording pauses and
the live JPEG stream shows the page responding until you release the button.
A frame the client has not read yet is replaced by the
next, never queued. Sending anything or hanging up unwatches; the tab
closing ends the stream with one `watch_ended` (`unknown_tab`), and so does the
end of a session's Firefox (`host_gone`), before the session itself ends.
While the app that hosts a session's tabs is away, the stream sends nothing and
`watched_dialog` answers `host_unavailable`; both go on once it is back. A watched
session does not settle. A hosted WebKit session's tabs are already visible in
its app: watching one is `unsupported`. A Chromium tab is captured only after it
paints something new, which a screencast of the watch's own reports, and at
least every 2 seconds: a still page costs the browser about 1% of a core.
While the page keeps changing, the watch captures at each tick, about 10% of
a core on an animating 1280×800 page at 5 fps.

### Agent audit log

```sh
clast-browser journal list             # session, UTC day, event count
clast-browser journal show w2           # oldest first
clast-browser journal show w2 --json    # JSON array, including event IDs and revisions
```

The owner can read retained activity after the session ends. Each completed
agent change produces one event, even without an action ID. A workflow
produces one event with the steps that passed. A change that opens a dialog
is complete. Host actions, failures and reads have no entries.

An event from an agent that joined the session has `agent`, with the `name` it
asked under and its `grant` id. Agents with the same name have different
grants. The id is not the grant's token, and it stays in the journal after the
grant ends. Events of the session's own agent, and older ones, have no `agent`.

Events use Unix milliseconds for `at`. A ref resolved from a full or scoped
snapshot adds its target role, name, page URL and snapshot revision when
available. Workflow steps can include a CSS selector or navigation URL.
Dialog answers record whether the agent accepted or dismissed the dialog.
Values typed, filled, pasted or entered in a prompt use session-local
placeholders such as `{value_1}`. Workflow secrets use `[secret]` across the
session. Events and workflow steps also carry what a replay needs, each
field only when it applies: `key` for `press`, `key_down` and `key_up`, only
for named keys (Enter, Tab, ArrowDown and the like) and chords with
Control, Alt or Meta, never a letter, digit or space or Shift with one;
`option` for `select_option`, as a `{value_N}` variable; `gesture`, `origin`
and `unit` for `pointer`; `ms` for `sleep`; and for `wait` and `assert`,
`until` (`kind` of `text`, `url`, `visible` or `gone`, plus `text` for the
first two, with typed values as variables and secrets as `[secret]`) and
`timeout_ms`. A target named by a ref keeps that `ref`, which with the
event's `revision` tells whether two events acted on the same element.
The journal omits locator names containing a typed value and records
only the file count for uploads. URLs default to origins. Full URLs omit
credentials and redact known input values. URLs without a network origin are
omitted.

The daemon writes JSON lines in `<state-dir>/journal/YYYY-MM-DD-SESSION.jsonl`
with files readable by the daemon user. It expires files by their last write
time and removes the oldest files when the size cap is reached. If the newest
file alone exceeds the cap, it keeps the newest complete lines that fit in
half the cap. Owner reads see entries after the background writer saves them.
`journal.record = "off"` stops new entries. Existing entries remain
readable until they expire.

A `run_saved` replay (see [Saved workflows](#saved-workflows)) produces one
event with `name` set to the saved workflow, and the values it types join the
session's `{value_N}` placeholders. It lists no steps.

### History

The service keeps each top-level document a tab commits in
`<state-dir>/history.jsonl`, readable by the daemon user. Only the owner
token reads it, and MCP never exposes it: `history_list` (newest first, with
an optional `text` matched against URL and title, ignoring case, and a
`limit`), `history_delete` by entry id, and `history_clear`, all of it or
the entries since a time (SDK `Browser::history`, `history_delete`,
`history_clear`). A workspace token answers `forbidden`.

Each commit belongs to the person or to a session's agent, first match wins:

1. The person's: the host app reports it started the navigation
   (`initiator: "person"` on its `committed` event, also for a held native
   tab), the person holds the tab (takeover or drive), or a call from the
   person's app on that tab is running.
2. An agent's: that agent's call on the tab is running, from the request
   until the tab's navigation settles after the reply (at most one second
   after it).
3. Otherwise the tab's previous commit's. A tab a call opened is its
   caller's. History does not follow a tab's `opener`, so a tab a page
   opened takes the attribution of a call running in the session, else of
   its last commit.

Agent entries carry the session id in `agent` and are stored only with
`history.record_agents = "on"`. Entries older than `history.retention` are
removed. Both keys take effect when the daemon next starts.

### Asking for the person

An agent stuck on a login, CAPTCHA or confirmation calls
`request_human{tab, reason, detail?}` instead of guessing (MCP tool
`request_human`, CLI `clast-browser request-human TAB REASON [DETAIL]`).
`reason` is `login`, `captcha`, `confirm` or `other`; `detail` is at most
200 characters. The call answers at once with a request id (`h1`); asking
again for a tab whose request is open answers the same id and changes
nothing. Asking on a tab the person has taken over is
`under_human_control`.

The request ends when its agent calls `request_human{tab, resolved: true}`
(CLI `request-human TAB --resolved`), when the person takes the tab over, or
when the tab closes or its browser exits. The workspace's events carry
`human_requested` and `human_request_ended` (`resolved` or `taken_over`); a
close or a browser exit sends no event of its own. `list_sessions` lists each
open request under `human_requests` (the CLI's `needs` column, `TAB:REASON`),
and an open request keeps the session from settling.

An `mcp_auto` session settled for `sessions.keep_settled` (24 h) is ended
the same way as `end_session`. Explicit sessions settle but end only by
`end_session`. Sessions live in the daemon's memory: a restart ends every
session, settled ones included.

### Who each session is

Each session gets an `identity` the service picks; a client cannot choose
any of it. `list_sessions` and every `tab_opened` event carry it, and
every tab of a session shows the same one.

- `color`: an index into `SESSION_COLORS`, 8 colorblind-safe colors (Okabe-Ito
  based). Live sessions have different colors while 8 or fewer are live. A
  session's color is freed when it closes; the next session with the same
  session key within 2 min gets it back.
- `glyph`: two characters from the agent's label, else its worktree's
  name (`board-drag` → `BD`), unique among live sessions: a clash adds a
  digit (`B2`). Before the agent reports it is `AG`, with a digit as needed.
- `silhouette` (0–11, unique among live sessions of one color),
  `avatar_seed` and `recipe`, for avatars. The seed comes from the session
  key when there is one, so a harness session keeps its avatar.

After connecting, the MCP server and CLI send `report_context` with their
client name, pid, cwd, git worktree, branch and `CLAST_BROWSER_AGENT_LABEL`.
`list_sessions` shows the last report as `agent.reported`, unverified.
Next to it, `agent.peer` is what the service itself read of the connection's
peer process: its pid (`SO_PEERCRED` on Linux, `LOCAL_PEERPID` on macOS), its
parent's pid (for the MCP server: the agent) and its cwd, from `/proc` or
`proc_pidinfo`. `agent.pid` is `verified` when the reported pid is the
peer's, `mismatched` when not, and `unknown` where the OS does not tell.

### Reconnecting after an MCP restart

The MCP server keys the session it makes on the harness session that
started it, so a restarted or resumed MCP server gets the same session,
tabs, color and glyph back. At start it reads the first set of
`T3CODE_THREAD_ID`, `CLAUDE_CODE_SESSION_ID` and `CODEX_THREAD_ID` from
its inherited environment and sends a hash of the variable name and value
as `session_key`; the service never sees the raw id. Before asking to join
the visible window it calls `resume_session{session_key}` (owner only):
an `active` or `settled` session made with that key answers `resumed` with
one more agent token. Earlier tokens keep working, so a process of the same
harness session that is still running is not cut off; all of them end with
the session. An unknown, `ending` or closed one is
`unknown_session`, and the server goes on to join or mint as before;
`create_workspace{session_key}` resumes instead of minting a second
session for the same key. Without any of the variables the agent gets its
own session that no other process reaches. A joined window's grant is not
keyed: after a restart the agent asks to join again.

Claude Code passes its environment, `T3CODE_THREAD_ID` and
`CLAUDE_CODE_SESSION_ID` included, to stdio MCP servers. Codex starts MCP
servers with a reduced environment; to key Codex sessions, list
`CODEX_THREAD_ID` (or, under T3 Code, `T3CODE_THREAD_ID`) in the server's
`env_vars` in `~/.codex/config.toml`.

## Reply identity

Workspace replies and errors include `identity` with the engine and the
mode (`headless` for the service's Chromium, `visible` for hosted views).
A hosted workspace learns its engine when the host attaches. Replies about
a known tab include its `incarnation`, and tab lists carry it on each entry.
The incarnation stays stable through navigation, reload, sleep and host
reconnect. Opening a new tab creates a new address and incarnation.

The SDK exposes response metadata through `Client::last_identity` and
`Client::last_close_reason`. MCP ends each tool result with a
`browser: <identity>` text line and puts both in the result's `_meta`
(`clast.dev/identity`, `clast.dev/close_reason`), not in
`structuredContent`, which Claude Code shows instead of the text;
the CLI prints it on stderr, and `tabs` lists each tab's incarnation as
its second column and ends the line of a tab whose page crashed with
`crashed`, as `sessions tabs` does. The last 64 closed tabs in a workspace
answer `tab_closed` with a `close_reason` of `client`, `page`, `person`,
`browser_exit` or `unknown`. The service keeps reasons in closure order
for the life of the workspace, including across Chromium restarts. Older
addresses answer `unknown_tab`. In Chromium, a call that still runs when its
tab closes answers `tab_closed` too, unless it has its result by then.

## Use it from an agent

The MCP server and the CLI find the daemon through the same settings:

| Variable                  | Default                                                                      |
| ------------------------- | ---------------------------------------------------------------------------- |
| `CLAST_BROWSER_STATE_DIR` | `$XDG_STATE_HOME/clast-browser`, else `~/.local/state/clast-browser`, on Windows `%LOCALAPPDATA%\clast-browser\state` |
| `CLAST_BROWSER_SOCKET`    | `<state dir>/browser.sock`                                                   |
| `CLAST_BROWSER_TOKEN`     | Unset. MCP and the CLI ask to [join the visible shell](#joining-by-approval) |

With `CLAST_BROWSER_SOCKET` and `CLAST_BROWSER_TOKEN` both set, no state dir is needed.

On Windows `CLAST_BROWSER_SOCKET` is a path too, but the service creates no file
there: it listens on a named pipe whose name is made from the path. Only your
account can connect, never from another machine, and a client refuses a pipe
another account made. The service creates its state directory for your account,
administrators and the system, and refuses to use one that another account can
open.

The service, CLI and MCP server run on x86-64 Windows. `clast-browser stats`
shows no processor time or memory there, and Firefox workspaces and
`install-service` are not available.

`cargo run --locked -p clast-browser-shell` opens the window there, the same one
as on Linux: the agents' sessions, one watched Chromium tab to take over and
hand back, and tabs of your own. Its icon in the taskbar's notification area lists the agents'
requests. The [Windows x64 setup](releases.md#windows-x64-setup) installs the
window and command together.

Start the daemon on those paths, then build the clients:

```sh
dir="${XDG_STATE_HOME:-$HOME/.local/state}/clast-browser"
cargo install --path crates/cli
clast-browser serve --socket "$dir/browser.sock" --state-dir "$dir"
```

Each MCP server process uses one workspace. Without a configured token, it
asks to join the visible shell on its first browser tool call. If no shell
is connected or the person denies the request, MCP creates its own headless
workspace with `<state dir>/owner-token`. Its tools are `open`, `navigate`,
`snapshot`, `inspect`, `accessibility`, `click`, `type`, `press`, `key_down`, `key_up`, `select_tab`, `pointer`, `fill`, `select_option`, `paste`, `screenshot` (viewport, full page
or one element), `compare_screenshots`, `tabs` and `close`. Refs are per tab, so pass the tab whose snapshot printed the
ref. `workflow` runs several steps in one call and `evidence` fetches what it
captured (see [Workflows](#workflows)). `notes`, `note_ack`, `note_answer`
and `note_image` work the person's notes, and `claim` and `release` take a
tab's notes so they arrive without polling (see [Notes](#notes)).
`request_human` asks the person to come to a tab (see [Asking for the
person](#asking-for-the-person)). `request_site_signin{site}` asks for their
sign-in to one site (see [Site sign-in for a headless
workspace](#site-sign-in-for-a-headless-workspace)). `claim_shared_tab{code}`
works in the one tab a person shared (see [An agent in a shared
tab](#an-agent-in-a-shared-tab)). `test_setup` gives a tab cookies, web
storage, scripts, a timezone, a language and a location before its page starts, in a private test workspace (see
[Test setup](#test-setup)). `request_rules` mocks, blocks or changes a
tab's requests there too (see [Rules for requests](#rules-for-requests)), and
`emulate_network` puts it offline or on a slow connection (see [Offline and slow
connections](#offline-and-slow-connections)). The evidence
tools are `console`,
`network`, `network_messages`, `request` and `response_body` (see
[Requests](#requests)), `scripts` (see [Scripts](#scripts)),
`site_brief` (see [Site brief](#site-brief)), `compare_screenshots` (see
[Comparing screenshots](#comparing-screenshots)), plus
`chromium_trace_start`, `chromium_trace_stop`, `chromium_record_start` and
`chromium_record_stop` for the `chromium.*` operations below. MCP clients such
as Claude Code accept only letters, digits, `_` and `-` in tool names, hence
the underscore. Console text, request details, messages, response bodies
and scripts arrive between untrusted-page-content markers. `chromium_trace_stop`
also marks function names and script URLs this way.

- Claude Code: `claude mcp add browser -- clast-browser mcp`
- Codex: `codex mcp add browser -- clast-browser mcp`
- Antigravity: `agy mcp add browser -- clast-browser mcp`
- Visible on macOS: add `--mode visible` or set `CLAST_BROWSER_MODE=visible`.
  With `own-space` instead of `visible`, the agent asks for its
  [project's own space](#a-projects-own-space) rather than your window.
- Firefox (Linux): add `--engine firefox` (or set `CLAST_BROWSER_ENGINE=firefox`),
  as in `claude mcp add browser -- clast-browser mcp --engine firefox`.

### Unattended runs

On a machine nobody watches, a prompt to join a window waits forever.
`clast-browser mcp --unattended` (or `CLAST_BROWSER_UNATTENDED=1`) never
asks: it works in a private test workspace or fails at once with an error
that says what to change. Interactive startup stays as above.

- It never joins a window, uses a kept CLI grant, resumes a session made
  without the option, works in a project's own space or claims a shared tab.
  `CLAST_BROWSER_MODE` or `--mode` with it is an error, and so are MCP's
  `claim_shared_tab` and `run_saved` and the CLI's `claim`, `notes` and
  `run` (a replay with the owner token), which act outside the workspace.
- A private test workspace runs headless Chromium unless `--engine` or
  `CLAST_BROWSER_ENGINE` names `chromium`, `webkit` or `firefox` (`auto`
  still means Chromium). An engine this host cannot run fails at once.
- With a harness session id it is that session's private workspace, so a
  restarted MCP server or the next CLI command reaches the same tabs.
  `create_private_workspace{engine, session_key}` keeps these keys apart, one for
  each engine asked for: they never resume another session or one on
  another engine, and `resume_session` never reaches them.
- Its agents can never ask for the person or for their sign-ins:
  `request_human`, `request_site_signin` and `fill_login` are `forbidden`
  for as long as the workspace lives. Sign in with a test account in the
  page. Its host token cannot make it joinable, answer a join or share a
  tab (`forbidden`), and a `hosted` private test workspace is
  `bad_request`.
- It connects with `private_hello` instead of `hello`: the service admits
  only an agent token of a private test workspace and refuses any other
  (`forbidden`) before the connection counts, revives a session or holds a
  sign-in. So `CLAST_BROWSER_TOKEN` is used only when it names a private
  test workspace, on the engine named if one is. A service from before this
  option refuses `private_hello` and `create_private_workspace`, and the
  client says to restart it; it never falls back to an ordinary workspace.
- `sessions list` in the protocol marks it `private_test`. It ends on its
  own once no agent has used it for `sessions.keep_settled`, like any
  workspace the MCP server made; `clast-browser sessions end ID` ends it now.
- At the service's [limit of sessions or memory](#limits-on-sessions-and-memory)
  it fails at once with `over_budget`. Set `CLAST_BROWSER_SESSION_WAIT` to a
  time up to `1h`, such as `5m`, to wait in line that long (`off` does not
  wait). The CLI then says on standard error what holds the line back. Ctrl-C,
  or cancelling the MCP call, leaves the line.

From a shell, make one and export its token, then run commands with it:

```sh
eval "$(clast-browser workspace --unattended)"   # or --unattended --engine firefox
export CLAST_BROWSER_UNATTENDED=1
clast-browser open http://127.0.0.1:8000/        # prints t1
clast-browser snapshot t1                        # the same private tab
```

Under a harness that sets a session id (`T3CODE_THREAD_ID`,
`CLAUDE_CODE_SESSION_ID` or `CODEX_THREAD_ID`), `CLAST_BROWSER_UNATTENDED=1`
alone is enough; without one or a token the command fails and names
`workspace --unattended`.

#### Self-signed certificates on local hosts

A private test workspace can open a local HTTPS server that signed its own
certificate (#621). Name each host exactly:

```sh
clast-browser certificate-hosts add localhost   # any port
clast-browser open https://localhost:8443/
clast-browser certificate-hosts                 # lists the hosts
clast-browser certificate-hosts remove localhost
clast-browser certificate-hosts clear
```

MCP's `certificate_hosts{add, remove, clear}` takes a host or `"clear": true`,
and lists the hosts without any of them. The SDK has
`automation().add_certificate_host`, `remove_certificate_hosts` and
`list_certificate_hosts`; the operations have the same names.

- **Where:** only in a private test workspace, else `forbidden`. Chromium only:
  an engine without the `local_certificates` capability answers `unsupported`.
- **Hosts:** `localhost`, a name under it, a loopback address (`127.0.0.0/8`,
  `::1`), or a name that the system resolves to loopback alone, looked up again
  for each certificate. A scheme, port, path, `*` or final dot, a LAN address
  and more than 16 hosts are `bad_request`, and nothing changes.
- **Reach:** all tabs of the workspace, with their popups, frames, dedicated
  workers and WebSockets. Another workspace, a later session and the system's
  trust store never see it. It lasts through an idle unload and a browser
  sleep, and ends with the workspace or when its browser crashes.
- **What is accepted:** only an unknown issuer. That includes a self-signed
  certificate that has expired or names another host, which Chromium reports
  the same way. A certificate of a known issuer with an error still fails.
- **What still fails:** every other host, also behind a redirect, with its own
  certificate error in the reply and in `network`. While the workspace has a
  host, the tab then stays on the page it shows; without one it goes to
  Chromium's error page, and a reload there replies like one that worked. A
  service worker's script does not load from an accepted host either.
- **Aborted while a frame loads:** Chromium drops the certificate checks it is
  waiting for whenever a page or a frame finishes loading, and aborts those
  requests. A page with frames that opens many connections at once can lose one
  on its first load, most of all over HTTP/1.1. Where `network` lists the
  request, it says that Chromium dropped the check. Load the page again: a
  connection that is open needs no new check.
- **After a removal,** a connection that is already open stays usable until it
  closes. The next one fails. Restart the server or start a new test session
  to be sure.

An MCP server keeps the build it started with. When the service is a newer
build, the server's instructions and its first tool result name both builds
and say what to do: restart the server, or connect the agent again when it is
registered with an older copy.

On macOS and Linux, each start of a nightly, alpha or release app updates the agents
that an older build of its channel connected under Settings > Agents: the
link, the registration and the skill. The agent's row then says “Updated to …”,
or why it could not, with Retry. Entries you turned off, gave options of their
own, or pointed at a newer or local build stay as they are. So do Claude Code's
entries when several of its scopes have one, until you choose Retry or Fix.
`sessions.update_agents = "off"` turns this off. On Linux, a window started on
one tab, or with `CLAST_BROWSER_SOCKET` but no `CLAST_BROWSER_STATE_DIR`,
updates nothing.

### The `/clast-browser` command

`/clast-browser <url> [what to check]` (`$clast-browser` in Codex) has the
agent open the page in a new tab of its own, claim the tab's
[notes](#notes) and watch for them until you are done, with the recipe from
[Waiting for notes in any harness](#waiting-for-notes-in-any-harness). The
agent also loads it on its own when asked to view a page. It is the skill in
[`skills/clast-browser/SKILL.md`](../skills/clast-browser/SKILL.md).
`/clast-browser claim <code>` has the agent work in the tab a person shared
instead ([An agent in a shared tab](#an-agent-in-a-shared-tab)). Claude Code
and Antigravity take the `/clast-browser` form, Codex `$clast-browser`; any
agent that loaded the skill also follows a pasted code on its own.

On macOS and Linux, Settings > Agents > Connect installs it next to the MCP entry:
`~/.claude/skills/clast-browser/` for Claude Code, `~/.agents/skills/` for
Codex (read whatever `CODEX_HOME` is) and `~/.gemini/config/skills/` for Antigravity. Remove deletes it, and
a copy from another build shows Fix. The app owns that file: an update
overwrites changes you make to it. Elsewhere, copy that directory into the
agent's skills directory.

Visible mode asks Clast Browser to open a window without taking focus when
no host is connected. It waits up to 60 seconds in total for the window and
the [join flow](#joining-by-approval). If the app cannot open, the person
denies the request, or the wait times out, MCP reports the reason in the
first tool reply and uses its own headless Chromium workspace. The mode flag
wins over `CLAST_BROWSER_MODE` and cannot be combined with `--engine`.
`CLAST_BROWSER_ENGINE` applies when visible mode is off. A configured token
or a resumed harness session still takes precedence.

After an agent joins, its first new tab is selected and the window appears if
needed, without taking keyboard focus. The app posts an “opened a visible
tab” notification you can click to show that tab. If you are in a fullscreen
app or the window is on another Space, the app only notifies you.

`view.agent_open` changes that for agents that ask for a visible browser:

| Value                     | Window                      | “Opened a visible tab” notification |
| ------------------------- | --------------------------- | ----------------------------------- |
| `show_inactive` (default) | appears, without taking focus | yes                               |
| `notify`                  | stays as it is, or off screen | yes                               |
| `none`                    | stays as it is, or off screen | no                                |

With `sessions.auto_allow_join` off, `notify` and `none` let you approve a
joining agent in a notification with **Allow** and **Deny**, or in the menu-bar item, which shows how many agents
wait. That question is asked with `none` too. Deny, or no answer within 60
seconds, leaves the agent headless. Choose **Open Browser** in the menu-bar
item to see the agent's tabs.

`--engine` takes `auto`, `chromium`, `webkit`, or `firefox`. The flag wins over
`CLAST_BROWSER_ENGINE`, which wins over `sessions.engine` in the settings file.
For a new workspace, `auto` uses WebKit on macOS and
Chromium on Linux and Windows, including headless sessions. WebKit needs the
Mac app and a graphical login session. If the app cannot host the workspace,
the call fails with the cause. Select `--engine chromium` to use Chromium.

An explicit engine skips joining the visible window and creates a workspace
on that engine. Firefox workspaces are [Linux only](#firefox-workspaces).
A restarted server still resumes its harness session with the same engine.
A `CLAST_BROWSER_TOKEN` selects its existing workspace. The server reports
on stderr when it ignores an explicit engine in favor of that token.

On a Mac with the Clast Browser window open, the CLI needs no token: its
first run joins the window and acts there (see
[Joining](#joining-by-approval) for the Allow prompt you can turn on). It keeps the
grant in `<state dir>/cli-grant` (readable by you only), so later runs do
not ask again. A grant revoked in **File → Manage Approved Agents**, or one
of a window that is gone, is forgotten and the next run asks again. With no
window open, a run without a token fails instead of using a new, empty
workspace. For a headless workspace of its own, export a token:

```sh
eval "$(clast-browser workspace)"   # exports CLAST_BROWSER_TOKEN
tab=$(clast-browser open http://127.0.0.1:8000/counter.html)
clast-browser snapshot "$tab"
clast-browser click "$tab" e1
clast-browser tabs
clast-browser downloads                      # what became of each, and its path if shared
clast-browser close "$tab"
```

`--help` or `-h` after any command prints the usage and exits 0, without a
service, a token or a window. Where a command takes free text, as `type` and
`paste` do, it is that text.

A command whose reader closes the pipe early, as `grep -q` and `head` do, still
does its work and ends with the exit code it would have had: 0 if it succeeded.
The rest of its output is dropped, and `notes watch` ends at its next line. Any
other failure to write the output, such as a full disk, exits 1 with a message.
The servers `serve` and `mcp` have no such rule.

In PowerShell, set the token with
`$env:CLAST_BROWSER_TOKEN = (clast-browser workspace) -replace '.*='`.

Use `clast-browser workspace --engine chromium` to select Chromium explicitly.
A replay that creates its own workspace accepts the same option as
`clast-browser run NAME --engine chromium`.

## Tab viewport

On Chromium, Firefox and macOS WebKit, `Client::set_viewport(&tab,
Some(Viewport::new(393, 852, 3.0)))` gives that tab a 393 × 852 CSS pixel
viewport. The page sees `devicePixelRatio` 3 and a viewport screenshot is
1179 × 2556 pixels. Other tabs keep their own sizes. Pass `None` to restore
automatic sizing and scale. On a mounted WebKit tab this uses the latest
window bounds, including any resizes during the override.

Agents set it the same way from MCP, the CLI and a workflow (#612). A
viewport is a preset, `WIDTHxHEIGHT` with an optional `@RATIO` (default 1), or
`reset` for automatic sizing:

```sh
clast-browser viewport-presets            # name, kind, WIDTHxHEIGHT@RATIO
clast-browser viewport t1 phone           # 393 x 852 at 3x: a 1179 x 2556 screenshot
clast-browser viewport t1 412x915@2.625
clast-browser viewport t1 reset
```

MCP's `set_viewport{tab, viewport}` takes the same string, and
`browser_help viewport` lists the presets. A workflow step is
`{"step":"set_viewport","preset":"phone"}`,
`{"step":"set_viewport","width":500,"height":400,"scale":1.5}` or
`{"step":"set_viewport","reset":true}`; it resolves a preset when the workflow
is read, so a page loaded after it sees the new size. The presets are
`VIEWPORT_PRESETS` in the protocol crate:

| Preset | Kind | CSS size | Ratio |
| --- | --- | --- | --- |
| `phone` | phone | 393 × 852 | 3 |
| `phone-small` | phone | 375 × 667 | 2 |
| `phone-android` | phone | 412 × 915 | 2.625 |
| `tablet` | tablet | 820 × 1180 | 2 |
| `tablet-landscape` | tablet | 1180 × 820 | 2 |
| `tablet-small` | tablet | 744 × 1133 | 2 |
| `laptop` | desktop | 1440 × 900 | 2 |
| `desktop` | desktop | 1920 × 1080 | 1 |

An unknown preset, a preset with a size or reset, half a size or a size out
of range is refused before anything is resized (`bad_request` in MCP and
the service, exit 1 in the CLI). Touch input and the user agent do not
change; [`emulate_device`](#touch-and-a-mobile-user-agent) sets those.

On Chromium, a page that crashes before or during the call leaves the tab at
the size it had. If a call opened a [dialog](#dialogs), the page has the new
size once the dialog is answered. A call refused because one is open changes
nothing.

Check `workspace_capabilities` for `set_viewport`. A hosted workspace supports
it only when the app declares it. The Mac app uses WebKit's private device
scale override and omits the capability if that API is unavailable. WebKit
can round fractional pixel dimensions down.

## Tab media preferences

On Chromium, set a tab's CSS `prefers-color-scheme` and
`prefers-reduced-motion` through MCP's `emulate_media` or the CLI (#613).
The overrides apply to one tab. Its page sees them through CSS and
`matchMedia`, including in its first script after a reload.

```sh
clast-browser media t1 --color-scheme dark --reduced-motion reduce
clast-browser media t1 --color-scheme light
clast-browser media t1 --color-scheme default --reduced-motion default
```

In MCP, pass the tab and at least one of `color_scheme` (`dark`, `light`,
`default`) or `reduced_motion` (`reduce`, `no-preference`, `default`). Omitting
a feature keeps its current setting. `default` follows the browser's
underlying preference for that feature. Check `workspace_capabilities` for
`emulate_media`. Other engines return `unsupported`. If the page crashes and
the call answers `page_crashed`, the tab keeps the preferences it had.

The override reaches the page and its frames, a cross-site frame included.
`matchMedia` answers the new value at once; the page's `change` listeners run
on its next frame, which a tab in the background gets later, so read a page
that reacts to them with a workflow `wait` step rather than at once. Journal
events record the call, but `journal save` cannot replay it yet.

## Run a page script

Start a [private test workspace](#unattended-runs) and open a Chromium tab.
Call MCP's `run_page_script` with `tab` and `source`, or use the CLI.

```sh
clast-browser run-page-script t1 'await Promise.resolve({title: document.title})' --timeout-ms 1000
clast-browser run-page-script t1 - < script.js
```

With `-` the CLI reads the source from standard input: a script of several lines
needs no quoting, and other processes cannot read it from the arguments.

The browser runs the script in the current document's main frame and awaits
its completion value, which is that of the last expression: write it without
`return`, and put an object literal in parentheses. Use top-level `await`
directly. Values follow `JSON.stringify`, so a DOM node gives `{}` and `NaN`
gives `null`. Bindings such as `const` remain available to later calls in the
same document. Navigating to a new document clears them. While the tab loads
another document, the call fails as `busy`: try again once it shows. A new
document can still be parsing then, so check `document.readyState` or use a
workflow `wait` step first.

The CLI and MCP print the outcome followed by the untrusted content marker.
Both SDK clients return a `PageScriptResult` with `outcome` and `content`.

| Outcome | Marked text | CLI exit | MCP `isError` |
| --- | --- | --- | --- |
| `returned` | JSON, including `null` | 0 | omitted |
| `undefined` | Empty | 0 | omitted |
| `threw` | Exception detail, including syntax errors and top-level `await` rejections | 1 | true |
| `rejected` | Rejection detail from a promise returned as the completion value | 1 | true |

Exception and rejection details contain the error name and message, or the
string form of the thrown value. Chromium limits the detail to 2 KiB and
omits the stack. A function, symbol or cyclic value as a result fails
serialization. A malformed CLI command exits 2. A service error exits 1
and MCP reports it with `isError: true`.

Source is limited to 32 KiB, also from standard input. The optional time limit is `timeout_ms` in MCP
and both SDK clients and `--timeout-ms` in the CLI. It defaults to 5000 ms
and accepts whole numbers from 100 through 30000 ms. Chromium can take a
short time to clean up after the deadline. Chromium refuses object and
promise results above 16,384 UTF-16 code units of serialized JSON in the renderer.
Chromium sends primitive strings from direct evaluation whole, so the daemon
rejects returned or thrown strings above the limit on arrival.
The service also limits the final JSON to 64 KiB after redaction. Navigation or lost
control ends the call and stops code that is running. It does not undo
changes or cancel what the page still waits for: code after an unsettled
`await`, timers and network requests can run later, also while a person
controls the tab. Navigate to drop them. An error in that later code is in
[`console`](#console), not in a reply. The tab can take another call after
cleanup.
If the page stays busy for the whole time limit before the script can start,
the script does not run and the page keeps working, for example on a
calculation an earlier script began: try again. Code that never ends then
keeps the tab busy: navigate or close the tab.
Chromium cannot stop every script: a thrown error whose `name` getter never
returns is one. The call then takes about 10 seconds longer, a little more
with popups, and times out, and the
service unloads the page. Its state is lost and the next command loads it
again. A recording, trace, live view or other call on the tab holds that up,
and the error says so. Until it ends, commands that need the page fail at
once with `page_crashed`, or with `timeout` if the page was leaving for
another one. Once it ends, the service unloads the page. A page that shares
the process, as a popup of the same origin does, crashes too: navigate that
tab to load a page again, or close it.
If the script opens a [dialog](#dialogs), the reply is `dialog_open`
without the script's value. The rest of the script runs once the dialog is
answered, also when a person who took the tab over answers it.

The page's Content Security Policy and Trusted Types enforcement stay in
effect, including for `eval` and `Function` calls made by the script or page callbacks.

Page code can read or change the DOM, page globals, accessible cookies and
web storage, and anything else available to the page under its origin's
browser permissions. It can send requests using a test account's sign-in.
Use test accounts and fixture values. A page can alter how objects and promise
results are serialized and can transform or send values it can read. The usual
credential and known-secret filters apply to results and exception details.
The journal records the operation without its source, result or exception detail,
and as `done` also when the script threw or rejected.
A script that writes a value to the page or sends it over the network
creates ordinary page activity. Shells can retain command arguments.

Only the private workspace's agent can run page scripts. Shared tabs and
personal workspaces are refused, as are tabs under human control. `run_page_script` in
the workspace capabilities says that the engine can do it, and every
workspace on that engine lists it. Engines without it answer `unsupported`. Use [Scripts](#scripts) to inspect existing page code.

## Touch and a mobile user agent

On Chromium, give one tab touch input, a phone's user agent, or both, through
MCP's `emulate_device` or the CLI (#622):

```sh
clast-browser device t1 phone                      # size, touch and user agent
clast-browser device t1 phone --user-agent default # size and touch
clast-browser device t1 --touch on
clast-browser device t1 --touch default --user-agent default
```

The presets are those of `set_viewport`, which still changes only the size. A
phone preset adds touch and the mobile user agent, a tablet only touch, and a
desktop clears both. `touch` (`on`, `default`) or `user_agent` (`mobile`,
`default`) in the same call wins over the preset. Without a preset, what a call
leaves out stays as it is. A reset keeps the size; use `set_viewport` for that.
Call it before you navigate: the request and the page's scripts then see the
device from the start. After a change on a loaded page, reload it. An unloaded
tab stays unloaded, and its next page has the change.

With touch on, the page reports 5 touch points, has touch events and matches
`(pointer: coarse)`. An agent's input is one finger:

| Call | What the page gets |
| --- | --- |
| `click`, `pointer` click | A tap: touch and pointer events, then `click`. |
| `pointer` drag | A swipe. It scrolls what a finger would, by about its length, and the page comes to rest before the call returns. It goes on when the element moves, as scrolling moves it. |
| `pointer` down, move, up (MCP and the SDK) | One finger held across calls. Points count from the element's box, which moves when the finger scrolls it. Only `down` scrolls its point into view. For `move` and `up`, a point out of view is refused and the finger stays down. After a quick lift the page can scroll on. |
| `pointer` hover, or move with no finger down | Nothing: the call answers `unsupported`. |
| `pointer` wheel | A mouse wheel, as without touch. |

Before a tap in a frame, the page still gets one mouse move, which finds the
frame. On Linux, Chromium itself can send one mouse move to (0, 0) while a tab
first loads a page of a site. A person who takes the tab over keeps their
mouse.

The mobile user agent is Chrome's own on Android (`Android 10; K`, `Mobile`),
with this Chromium's major version. Requests and `navigator.userAgent` carry it,
in frames of other sites and in dedicated workers too. Shared and service
workers keep the browser's own, as tabs share them. The client hints agree
(`Sec-CH-UA-Mobile: ?1`, platform `Android`) with these limits: the brand is
`Chromium`, not `Google Chrome`, the platform version is always `10.0.0`, and
the model is empty. There is no other user agent to choose.

A tab the page opens starts without these overrides. They last until the tab
closes, also when it unloads and loads again. A page that crashes before or
during the call leaves the tab with the touch input and the user agent it had.
In rare cases a call for both has changed only the user agent by then, and its
error says so. Check `workspace_capabilities` for `emulate_device`; other
engines return `unsupported`. Journal events record the call, but
`journal save` cannot replay it yet.

## Offline and slow connections

In a [private test workspace](#unattended-runs) on Chromium, put one tab
offline or on a slow connection, and back online (#623):

```sh
clast-browser emulate-network t1 offline
clast-browser emulate-network t1 slow --latency-ms 400 --download-kbps 1600 --upload-kbps 750
clast-browser emulate-network t1 online
```

MCP has `emulate_network{tab, state, latency_ms, download_kbps, upload_kbps}` and
the SDK `automation().emulate_network`. Each call replaces what the tab was on.
Your connection to the service is not affected, so you can always bring the tab
back.

- **`offline`:** requests and navigations fail with `ERR_INTERNET_DISCONNECTED`
  and new WebSockets fail. `navigator.onLine` is false, and the page gets its
  `offline` event, then `online` once it is back. What the browser has cached can
  still load.
- **`slow`:** needs at least one limit. `latency_ms` (1 to 60000) is how long
  each request waits for its answer at least. `download_kbps` and `upload_kbps`
  (1 to 10000000) are kilobits per second, which the page's requests share, those
  of its workers included. A frame of another site can have a share of its own.
  What you leave out has no limit.
- **Requests under way** are not cut off by `offline`: they finish. One that only
  waits for its `latency_ms` goes on at once when the tab changes.
- **Refused:** a limit out of range, or one with `online` or `offline`, is
  `bad_request` and changes nothing. An ordinary workspace answers `forbidden`, an
  engine without the `emulate_network` capability `unsupported`. A page that has
  crashed or shows a dialog takes no change: load a page or answer the dialog
  first.
- **Reach:** the page, its frames, their dedicated workers and the page's service
  workers, from the first request of each. Not shared workers. A WebSocket that
  was open before stays open, but carries nothing while the tab is offline, and
  has no `latency_ms`. A frame of another site can still read `navigator.onLine` as
  true while its requests fail.
- **Service workers:** the tabs of a site in one workspace share its service
  worker, so its own requests fail or slow down for all of them. It is offline
  while any tab that shows its site, or is on its way there, is offline, and back
  once none is. That goes for each worker of the site, whatever its scope. A
  site's first worker cannot register meanwhile either, as its script does not
  load. When several of them are slow, it has the longest `latency_ms` and the
  lowest speeds of all.
- **Other tabs** keep their network otherwise, but Chromium keeps
  `navigator.onLine` for each process. A page's popup of the same site shares the
  page's, unless it opened with `noopener`. It can read false as well, and when it
  navigates or closes the offline page reads true again and gets an `online`
  event, while its requests still fail. The same call again sets it right. Use a
  second workspace for a tab that must not notice.
- **Lifetime:** until the next change or until the tab closes, through navigations,
  a crash and an idle unload. A change to an unloaded tab does not load it. An
  unloaded tab that is offline comes back as the browser's error page, unless a
  service worker answers for it: go online, then navigate. A tab the page opens starts online.

Journal events record the call, but `journal save` cannot replay it yet.

## Test setup

In a [private test workspace](#unattended-runs), give a tab what its next page
starts with. A cookie and a language are there before the first request, storage,
scripts, a timezone and a location before the page's first script:

```sh
t=$(clast-browser open)                          # blank: nothing has loaded yet
clast-browser test-setup $t add - < cookie.json  # keeps a value off the command line
clast-browser test-setup $t add '{"local_storage":{"origin":"http://127.0.0.1:3000","items":{"theme":"dark"}}}'
clast-browser test-setup $t add '{"script":{"source":"Math.random = () => 0.5"}}'
clast-browser test-setup $t add '{"timezone":"Europe/Berlin"}'
clast-browser navigate $t http://127.0.0.1:3000/
clast-browser test-setup $t                      # s2  script  any origin  source: 23 bytes
clast-browser test-setup $t remove s2            # or: clear
```

MCP's `test_setup{tab, add, remove, clear}` takes the same item, an id or
`"clear": true`, and lists what waits without any of them. The SDK has
`automation().add_test_setup`, `remove_test_setup` and `list_test_setup`; the
operations are `add_test_setup`, `remove_test_setup` and `list_test_setup`.
Elsewhere than in a private test workspace they answer `forbidden`, and
without the `test_setup` capability (every engine but Chromium) `unsupported`.

| Item | Fields | Reaches | Lasts |
| --- | --- | --- | --- |
| `cookie` | `origin`, `name`, `value`; optional `domain`, `path` (default `/`), `secure`, `http_only`, `same_site` (`strict`, `lax`, `none`), `expires` (Unix seconds) | Every tab of the workspace, by the browser's own cookie rules. Without `domain` only the origin's host, on any port | Set at once; until it expires, the page or an `expires` in the past deletes it, or the workspace ends |
| `local_storage` | `origin`, `items` | The origin, in every tab of the workspace once written | Written once; then the page's own |
| `session_storage` | `origin`, `items` | The origin in this tab | Written once; then the page's own |
| `script` | `source`; optional `origin` | This tab's documents on `origin`, or all of them | Runs in each new document until removed |
| `timezone` | An IANA name, such as `"Europe/Berlin"` | This tab: `Date` and `Intl` | At once, until removed or replaced |
| `language` | One tag, such as `"de-DE"` | This tab: `navigator.language`, `Intl` and `Accept-Language`, which then says `de-DE,de;q=0.9` | At once, until removed or replaced |
| `location` | `latitude`, `longitude`; optional `accuracy` in meters (default 10) | This tab: what `navigator.geolocation` answers a page that has the permission | At once, until removed or replaced |
| `location_permission` | `origin`, `state` (`granted`, `denied`, `default`) | The origin, in every tab of the workspace | At once, until another `state` or the workspace ends. `default` is as before: a page that asks is denied, as nobody can answer it |

- **Order:** waiting items apply in the order they were added. Storage waits for
  the tab's next document on its origin, however many others load before, and
  replaces the keys it names. A reload after that keeps what the page changed.
- **Place** (#624)**:** a timezone, a language and a location are independent, and
  a tab has one of each. Adding another replaces it, and removing one ends only
  that. They hold in the tab's page, its frames and their dedicated workers. Add
  them before `navigate`: a page that is open already has made its first request,
  and keeps `navigator.languages` until it loads again. With
  [`emulate_device`](#touch-and-a-mobile-user-agent) both apply.
- **Your real position** is never given. A page that has the permission in a tab
  without a location gets the error `POSITION_UNAVAILABLE`; one without the
  permission gets `PERMISSION_DENIED`, whatever the tab's location is. Browsers
  let a page ask only over `https` or from a loopback host.
- **Shared processes:** Chromium keeps the timezone and the language of `Intl` for
  a whole process, which a page can share with its popups. So those of the same
  site read their opener's, also when it changes later, and a tab that a page
  opened is refused one of its own with `bad_request`. Where Chromium gives a
  frame of another site a process of its own, a second tab with a page or frame of
  that site can share it, and what one tab sets or removes then shows there. Use a second workspace for a tab that must not notice. Service
  workers and shared workers are not covered.
- **Documents:** storage and scripts reach only the page itself. Nothing is written or run in its frames
  or in the tabs it opens. What those share by the browser's own rules they still
  share: a frame of the same origin the page's storage, a `window.open` tab a copy
  of its sessionStorage.
- **Scripts** run as the body of a function in the page's own world, so assign
  to `window` what the page should see. The page's content security policy does
  not stop them. The `scripts` tool does not list them.
- **Unloaded tabs** are not loaded for a change: what waits applies when the tab
  loads again. If that load is given up, its page has 10 seconds to end the script
  it is in; storage that one writes later can be written once more.
- **Removal** ends what waits. A cookie,
  storage that was written and the page a script already ran in stay as they are.
  Ids are not reused.
- **Sleep:** waiting items stay with the tab through an idle unload and a browser
  sleep.
- **Refused** with `bad_request`, changing nothing: an origin with a path or a
  host that is not ASCII (write `xn--...`), a source that does not parse, a cookie
  no server at the origin could set (a foreign `domain` or a public suffix, a
  broken `__Host-` prefix, `same_site` `none` without `secure`, `secure` without
  `https` or a loopback host), a timezone or language the browser does not know or a page's popup would get,
  coordinates out of range, over 256 KiB in one item and more than 32 waiting
  items.
- **Errors in the page:** a script that throws while it starts shows
  `failed: TypeError at line 2` in the list, until it next runs well, and its
  message in `console`; the page and the other items go on. What it throws later,
  from a callback, is in `console` only. A script that replaces the events of
  `window` can keep a later one from reporting, which then shows
  `failed: unknown`. Storage that does not fit shows `failed: QuotaExceededError`
  and is not tried again.

Replies about setup show origins, storage keys, source sizes, the timezone,
language and location, never a stored value or a source; an error names only its kind and line. The journal records only that
setup was added or removed, and hides cookie and storage values where a later
event would show one whole; so does the browsing history, if it records agents.
One shorter than four bytes, such as `2`, is hidden only where no letter or
digit touches it. A part of a value, such as a token inside stored JSON, they do
not know. Page code can read and send everything set up here, and a snapshot
shows what the page shows: use test credentials.

## Saved test sign-ins

Sign in with a test account once and reuse that in later
[private test workspaces](#unattended-runs) (#619), with MCP's `test_sign_in`
or the CLI. Chromium only; other engines answer `unsupported`. Only the
workspace's own agent may: an ordinary workspace, a feature or app grant and
the host token get `forbidden`.

```sh
export CLAST_BROWSER_UNATTENDED=1
eval "$(clast-browser workspace --unattended)"
clast-browser open http://127.0.0.1:3000/login   # sign in here
id=$(clast-browser test-sign-in save http://127.0.0.1:3000)

eval "$(clast-browser workspace --unattended)"   # a new, empty workspace
echo "$id" | clast-browser test-sign-in restore - # before it opens a tab
clast-browser open http://127.0.0.1:3000/account # signed in
echo "$id" | clast-browser test-sign-in delete -
```

`-` reads the id from standard input, which keeps it out of the process list;
`restore ID` and `delete ID` work too.

`save` takes 1 to 16 origins (`scheme://host[:port]`). Name each one the app
keeps something on. No request reaches them. The source workspace can end
afterwards.

| State | Restored |
| --- | --- |
| Cookies the origins are sent, session and `HttpOnly` ones and those of a parent domain included | Yes, with value, domain, path, expiry to the second, `Secure`, `HttpOnly` and `SameSite` |
| localStorage of the origins | Yes |
| Cookies that expired since the save | No; the reply counts the others |
| Partitioned cookies (`Partitioned`, CHIPS) | No |
| sessionStorage, IndexedDB, Cache Storage, service workers, open tabs | No |
| Anything of another site | No |

Cookies do not know ports, so `save` for one port also takes the cookies
another server set on the same host. localStorage with text that is not valid
Unicode (half a surrogate pair) makes `save` fail, since it would come back
changed.

A restore writes everything or nothing. It answers `bad_request` and leaves the
workspace as it was when:

- the workspace has or had a tab (one from before a browser crash does not
  count), any cookie, or localStorage of a saved origin, even if nothing was
  saved for that one;
- the file is damaged, or was saved by another engine or by a service with
  another file format;
- the browser refuses a cookie or an item.

Should the browser crash or fail to take back what it wrote, the workspace may
hold a part: every later call that uses the browser fails and says to end it.

A client that hangs up before the restore has the browser leaves nothing
restored; after that, the restore goes on without it. Opening a tab or saving
waits for a restore. A restore itself waits for no other call: while a tab opens or a save
runs in the workspace, it answers `busy`. An id that expired, was deleted or
never existed answers `unknown_signin`.

The service keeps the sign-in in `test-sign-ins/ID.json` in its state
directory, readable only by its user (mode 0600 in a 0700 directory on Unix;
looser ones are refused). After 7 days the id stops working and the service
deletes the file within an hour, or when it next starts. The file is not
encrypted. Replies carry the id, the origins and counts, never a name or a
value. The id is all another private test workspace of the service needs, so
keep it out of logs. `delete` removes the file; a workspace that restored it
keeps its copy.

The journal does not record these calls. It and the browsing history hide
cookie and stored values as they do for [test setup](#test-setup). A page can
still show them itself.

## Snapshots and refs

A snapshot is the page's accessibility tree as indented lines. Elements an
agent can act on carry a ref:

```text
- document "Counter"
  - heading "Count: 0" [level=1]
  - button "Add one" [ref=e1]
```

An element with `draggable="true"` is marked `[draggable]` and carries a ref
whatever its role. One without a role shows as a `group`, and one without a
name is named by its text. Elements in closed shadow roots are not marked.

Refs belong to one page revision. A click moves the pointer onto the element,
then checks, in an isolated world the page cannot patch, that the element is
still attached and is what the pointer hits. If not, it fails (`stale_ref` or
`not_interactable`) without pressing. The press is then what a person
clicking there would do: how the page reacts (re-rendering, forwarding to a
hidden input) shows in the next snapshot. Refs from an earlier revision fail with
`stale_ref`; an old ref is never matched to a similar element on the new page,
and ref numbers are never reused within a tab. Snapshot text is
page-controlled and comes back as `Untrusted`. The SDK's `marked()` method
wraps it in boundary lines carrying a per-process nonce. The CLI prints
control characters other than tabs and line breaks as escapes such as `\u{1b}`,
so page text cannot clear the terminal; `--json` output is unchanged.

On Chromium a frame's document shows under its element, which names the
document's origin (`null` for one without an origin, such as a sandboxed frame):

```text
- Iframe "Payment" [frame=https://pay.example]
  - document "Pay"
    - textbox "Card number" [ref=e7]
```

`click`, `fill`, `type`, `press`, `select_option`, `paste`, `upload`, `inspect`
and a snapshot's `root` take a ref in a frame, of any origin. It belongs to the
document the frame showed: once the frame navigates or is removed the ref fails
with `stale_ref`, while refs in the rest of the page stay valid. A click also
checks every document around the frame, so an element that covers the frame
stops it. The page's origin rules stay as they are: scripts and CSS selectors do
not reach another origin's frame.

- A snapshot whose `root` is in a frame says so on its first line:
  `- button "Pay" [in frame=https://pay.example] [ref=e8]`.
- If a script moves the focus out of the element's document, also into a frame
  below it, text and keys still to come are not sent, and the call answers
  `not_interactable`. A key already down is still released. This holds for an
  element of the page itself, too.
- `pointer`, element screenshots and clips do not take a ref in a frame and
  answer `not_interactable`. An overlay reports its item as missing.
- Saved workflows find the page's own elements only, and a step recorded in a
  frame does not save.
- Any frame past the 64th or nested deeper than eight levels shows as
  `[frame unread]`, and so does one with a renderer of its own that does not
  answer within two seconds. A frame that shares the page's renderer, as most
  do in the pinned build, holds up the snapshot like a busy page.
- WebKit and Firefox show the frame element only.

A snapshot can be scoped (`Client::snapshot_scoped`, MCP `snapshot`'s
options, `clast-browser snapshot TAB --ref|--selector|--depth|--interactive|--max`):

- `root`: only one element and what it contains, its line at depth 0. A ref
  may name any element the tab's refs cover, also one from a pick or a
  workflow selector; a CSS selector names the first match. Engines and hosts
  declare it as the `snapshot_root` capability, and a selector also needs
  `locate`. Chromium and hosted WebKit have both; Firefox takes only a ref.
- `depth`: only lines that many levels below the top one. A kept line whose
  children were cut ends in `[+N]`; snapshot it as a root to see them.
- `interactive`: only elements with a ref and the frames that hold one,
  indented under the nearest such element that contains them.
- `max_items`: at most that many lines, after the other limits.

The reply's `omitted` counts the lines the scope left out of the root's
subtree.

WebKit and Firefox have limits of their own for one snapshot: 65,536 UTF-16 code
units of text, 4096 nodes, 64 levels, 512 new refs and 2048 refs in all. The
reply to one that reaches them has `engine_cut`, and its text ends in
`note "Snapshot truncated"` unless the options leave that line out. They apply
to what the engine read, so only a `root` shows the rest. A repeated call gives
up to 512 more refs.

#### Only what changed

`since` returns the changes since an earlier snapshot instead of the whole tree
(`SnapshotScope::since`, MCP `snapshot`'s `since`,
`clast-browser snapshot TAB --since start|BASELINE`). The first call passes
`start` and gets the whole snapshot with a `baseline`. A later call passes that
baseline and gets the changes with a baseline of their own:

```text
$ clast-browser snapshot t1 --since 33c419ce
url: https://shop.example/cart
changes: -3 +1 lines, a unified diff without context. Lines not shown are unchanged, refs included. A ref on a - line and on no + line is gone from this snapshot.
baseline: a74144f9
@@ -8,1 +8,1 @@ main
-    - button "Send" [ref=e5]
+    - button "Send" [disabled] [ref=e5]
@@ -30,2 +29,0 @@ list "Cart"
-      - listitem
-        - button "Remove tea" [ref=e15]
```

(The untrusted-content markers around the diff are left out here.)

- It is a unified diff without context lines. Line numbers count the lines of the
  two snapshots. The text after the second `@@`, if any, is the element around
  the change, and for one without a name also the first control in it, such as
  `listitem with link "Green tea"`.
- A line it does not name is as before, with the same ref. A ref that only `-`
  lines name is gone from the snapshot. An element replaced by one that looks
  the same shows as a `-` and a `+` line with different refs.
- An unchanged page answers `no changes in what this snapshot covers` and keeps
  the baseline: with `interactive` or `depth`, other lines may have changed. Any
  number of calls can name the same baseline, for example after a lost reply.

When a baseline does not serve, the reply is a plain snapshot and says why
(`Snapshot::compared`). A `ref` or selector that names nothing any more fails as
it does without `since`.

| Reason | What happened |
| --- | --- |
| `unknown_baseline` | It expired, or is of another tab or client |
| `navigated` | The tab shows another document, so every earlier ref is stale |
| `other_scope` | It was taken with other options |
| `truncated` | `max_items`, or the engine's own limit on WebKit and Firefox, cut lines or refs off. The reply has no baseline. After `max_items`, raise it or narrow the snapshot with `depth`, `interactive` or an element; after the engine's limit (`engine_cut`), narrow it to an element |
| `too_large` | The snapshot has more than 8 MiB of text. The reply has no baseline |
| `password` | It hides a password that the baseline may show: the tab's password fields held something new, or other lines of the page are masked now, also ones the options leave out |
| `shorter` | The whole snapshot is shorter than its changes |

A workspace keeps the 32 baselines used last and at most 8 MiB of their text, in
memory. They end with their tab, and when its browser exits or sleeps. The
person's app, each grant and the workspace's own token have baselines of their
own. A service from before this option answers with the whole snapshot and names
no baseline.

### HTML and selectors

A snapshot has no tags, classes or attributes. `inspect` (SDK, feature
`inspect`: `Client::inspect().element`, CLI: `clast-browser inspect TAB REF` or `--selector CSS`)
reads them for one element, with or without a ref, on Chromium and WebKit:

```text
path: html > body > main#shop > ul#results > li.row
li matches 3
the first is shown below; the first few are:
...
selectors:
  #results > li:nth-of-type(1)  (structure, matches 1, unique)
  li.row  (class, matches 3)
all like it: #results > li  (matches 3)
html:
<li class="row">
  <a class="css-4d5e6f" href="/p/1">Boots</a>
</li>
```

- **Selectors** that match only this element come first, and among those a test
  id, then an id, role and name, other attributes, classes, and its place below a
  named ancestor. After all of them come those with a name that a build tool or
  framework seems to have made up, marked `generated`. That is a guess from the
  name's shape.
- A selector marked `unique` works as a workflow `selector` unchanged. A role and
  name is no CSS selector, so it never is.
- `similar` ("all like it") is for an item of a list or a part of one: the
  selector that matches the same element in every item.
- **HTML** goes `depth` levels down (3, at most 24) and is cut to `max_bytes`
  (8 KiB, at most 256 KiB). Long texts and attributes are shortened, and scripts,
  styles and frames are shown empty.
- `place` says when the element is in an open shadow root or a frame. Only a ref
  reaches a frame of another origin. A selector is looked up there only if the document has no match, and none of the
  element's selectors is `unique`, because a selector run on the document does
  not reach it.

It only reads, in an isolated world that the page's scripts cannot patch. Firefox
answers `unsupported`. [Credentials](#credentials-in-replies) are hidden as in
replies about traffic. In addition:

- The `value` of every field people fill in and of every hidden field reads
  `[redacted]`, and so does the `content` or `value` next to a name that says it is
  a credential, such as `<meta name="csrf-token">`. Buttons, checkboxes, radio
  buttons and options keep theirs.
- What the page's password fields hold now is `[secret]` wherever the page
  repeats it. A text or attribute with a URL-, form-, JSON- or HTML-encoded copy
  is hidden whole.
- A selector with a hidden value in it is left out.

On WebKit, a password that is no longer in a password field is not known, so a
copy the page keeps elsewhere shows.

### Accessibility check

`accessibility` (SDK, feature `inspect`: `Client::inspect().accessibility`, CLI:
`clast-browser accessibility TAB [--json]`, protocol `check_accessibility`) looks for
elements without an accessible name, on the page and in its frames. It only
reads. Chromium only: other engines answer `unsupported`, and a hosted
workspace does too.

```text
complete: 2 problems in 14 elements checked
- image_alt: image [ref=e7]: the image has no alternative text; add alt, or alt="" if it is decorative (WCAG 1.1.1)
- field_label: textbox [ref=e9] in a frame: the field has no label; add a <label> or aria-label (WCAG 1.3.1, 4.1.2)
```

| Rule | Finds |
| --- | --- |
| `document_title` | A page with an empty title |
| `image_alt` | An image without alternative text. `alt=""` marks a decorative one and passes. An `<svg>` counts only with a `role`. An image in a button, tab, switch, checkbox or the like counts towards that control's name instead, unless it can take the focus itself. |
| `button_name`, `link_name` | A button, `<summary>` or link without a name |
| `field_label` | A text, date, time or color input, dropdown, list, checkbox, radio button, switch or slider without a label. A `placeholder` or `title` passes. |
| `item_name` | A tab, menu item, tree item, progress bar or meter without a name |
| `frame_title` | A frame without a name |

- **Element**: a finding's `ref` works like one from a snapshot. Pass it to
  `inspect` for the HTML and selectors, or to `screenshot` for one outside a
  frame. `document_title` is about the page and has none.
- **Complete or not**: `complete` is false when a part could not be read, and
  `skipped` names it: a frame that did not load, did not answer in time, shows a
  PDF or has a role such as `img` (`frame_unread`), a `<canvas>` (`canvas`), or an
  `<object>` or `<embed>` (`embedded`). "No findings" says something only with
  `complete`. A page that does not answer at all is an error, not a report. So is
  one with a frame whose script never ends, which stops the page around it too.
- **Counts**: `checked` is how many elements a rule applied to. A report holds at
  most 100 findings and 100 skipped parts. `findings_omitted` and
  `skipped_omitted` count the rest and are left out when zero. A complete report
  can have omitted findings.
- **Page text**: a report quotes nothing from the page: no text, attribute, form
  value or address.
- The CLI exits 0 when it got a report, also with findings or an incomplete one.
  In a script, read `complete` and `findings` from `--json`.

The rules see the page as it is now, so wait for it to load and open menus and
dialogs first. These pass or are not looked at:

- content hidden from screen readers: inside `aria-hidden` or `inert`, or behind
  an open modal dialog
- what the browser names itself: a file input without a label is "Choose File",
  and an image button without `alt` is "Submit"
- an image with `alt=""` that can take the focus
- a `contenteditable` element without a role, and a frame with the role `none` or
  `presentation`

A clean report does not mean that a page is accessible. Check by hand whether
names, alternative texts and error messages make sense, color contrast, zoom and
reflow, use with the keyboard and focus order, headings and landmarks, the
page's language, captions, motion, and the page with a screen reader.

The Rust SDK exposes `back`, `forward`, `reload` and `stop`. Use a second
connection to stop an in-flight load. `tab_info` reports whether back and
forward are available. Tab info, snapshots and screenshots carry a tab-local
revision that changes on each committed main-frame document navigation, reload
or history restore. Fragment changes and other same-document navigations keep
the revision. `screenshot` and `screenshot_of` return the PNG in `Screenshot::png`
alongside `Screenshot::revision`.

## Keys

`type` inserts text at the caret. `press` sends a key or chord, such as
`Enter`, `Delete`, `Shift+Tab` or `Mod+A`: modifiers `Alt`, `Control`, `Meta`,
`Shift` and `Mod` (⌘ on macOS, Ctrl elsewhere), then a letter, a digit or a
named key (`Enter`, `Tab`, `Backspace`, `Delete`, `Escape`, `Space`, the
arrows, `Home`, `End`, `PageUp`, `PageDown`). An unknown name is a
`bad_request`, and so are copy, cut and paste chords (they would reach the
person's clipboard) and `Shift` with a digit (its symbol depends on the
keyboard layout; `type` the symbol instead). `fill` focuses a text field, selects all of it, replaces it and
returns the value the field then holds (empty for a password field, whose
value never leaves the page); an element that takes no text is
`not_interactable`. Both arrive as trusted input. Chromium sends browser
input events. Hosted WebKit sends native key events and text input
straight to the tab's view, never through the window server, so the
person's frontmost app, key window and cursor stay as they are, and the
app is not activated. A key the page doesn't handle never reaches the
host app's menus or key window: WebKit hands such keys back to the app,
and the host drops them, so an agent's `Mod+W` or `Mod+Q` can't close a
tab or quit. `Mod+A` would otherwise select nothing, so the host selects
all itself unless the page cancels the keydown; other menu shortcuts, such
as `Mod+Z`, reach the page as keys only. Key codes follow the US layout
with no input method: `Alt` chords send the plain letter, not the
character the person's layout would type. Hosted WebKit acts in the main
frame only, like its snapshots. A host declares `press` and `fill`; one
that doesn't answers `unsupported`.

### Native controls and pasting

`select_option` (SDK: `Client::select_option`, MCP: `select_option`, CLI:
`select-option TAB REF OPTION`) chooses one option of a `<select>`: the
first whose value is `option`, or else the first whose label is, so a value
wins over another option's label. The page gets `input` and `change`, and
the reply is the value and label the select then shows. No matching option,
a disabled option or select (also one in a disabled fieldset), a `multiple`
select and an element that is not a select are `not_interactable`.
Choosing the option already shown sends no events.

`paste` (SDK: `Client::paste`, MCP: `paste`, CLI: `paste TAB [REF] TEXT`)
focuses the element by ref when given, then sends the focused element
(inside open shadow roots too, and on Chromium inside closed ones) a
cancelable `paste` event whose `clipboardData` holds the text as
`text/plain`. Unless the page cancels it, the text is inserted as typed text.
The person's system clipboard is never read or written. The events are
synthetic (`isTrusted` is false), and the insertion's `beforeinput` says `insertText`, not `insertFromPaste`. A page
whose handler replaces the document gets no text, and the call fails
(`stale_ref` with a ref). On Chromium it fails the same way, and nobody gets
the event, when the focus moves away just before the paste. Pasting where
nothing is editable inserts nothing and still succeeds, as in a browser. A ref
in a frame sends the event to the field there. Without a ref, or with one to the frame itself, a focused frame of
another origin gets the text, and neither it nor the page around it gets an
event. Chromium and hosted WebKit implement both; the visible shell declares
them because it declares every operation its WebKit engine implements. On
hosted WebKit, `paste` with a ref also needs the element visible and
uncovered, as `click` does. Neither is a workflow step yet.

`upload` (SDK: `Client::upload` or `Client::upload_paths`, MCP: `upload`
with `paths`, CLI: `upload TAB REF FILE...`) sets a file input to files the
client sends. The client process (SDK, MCP server or CLI) reads any local
file; the service and the shell never open a path a client gives, and the
protocol has no field for one. Each file goes in three steps:
`upload_start` (name, type, size; the service answers an id),
`upload_chunk`s of at most 512 KiB before base64, so each message stays
inside the socket's 1 MiB, and one `upload` that commits the staged ids, in
order, to the input. A file is at most 50 MB, a workspace stages at most
100 MB at once (`busy` beyond), and an upload not committed within five
minutes is discarded (`unknown_upload` afterwards). An upload belongs to
the connection that started it: only that connection sends its chunks and
commits it, and closing the connection discards it, which also frees one
whose `upload_start` reply was lost. A chunk must start at the count
received so far, so a client that lost a chunk's reply resends from there.
A commit that fails keeps the files staged for a retry; one that succeeds
uses them up. `upload_discard` frees staged files early; the SDK sends it
when staging or a commit fails, so a failed call never holds the room.
A workspace also stages at most 64 uploads at once, empty ones included.
The SDK checks the count (at most 32 per commit) and the total size before
it reads or sends anything (`bad_request`), and reads only regular files, never past
50 MB. A file it cannot upload fails with the file's path and the reason
(`Error::File` in the SDK, `file: …` from MCP), and nothing is sent.
On Chromium and hosted WebKit the bytes go to an isolated world of
the page in 1 MiB chunks and the files are built there at the commit, so nothing is
written to disk and each file keeps the client's name and type; the page
process briefly holds about twice the files' size. The page gets synthetic
`input` and `change` events. A commit that ran counts as done even if the
page's `change` handler then navigates. A caller that goes away mid-transfer
never commits, and the page's partial copy is dropped; when a dialog opens
mid-transfer, the copy goes once the dialog is answered. An element that is not
an enabled file input, or several files for an input without `multiple`,
is `not_interactable`. The SDK and CLI set the type from the file's
extension for common types, else leave it empty. Firefox answers
`unsupported`. Not a workflow step yet.

### Dialogs

A click, key, navigation or workflow step that opens a modal JavaScript
dialog (`alert`, `confirm`, `prompt`, or a page's `beforeunload` prompt)
does not wait for it to close. It returns at once, as a result and not a
failure, with the dialog's kind and its message (and a prompt's default
text) between the usual untrusted markers: `Reply::DialogOpen` on the wire
and `Error::DialogOpened` from the SDK (the call ran). MCP returns a normal
(not error) result that starts `dialog_open: the action ran and opened a
KIND dialog` and then `message:` and the marked text; the CLI prints
`dialog_open: KIND` and the marked message on stdout and exits 0. A
workflow stops at that step with the later ones unrun, and the failed step
is `dialog_open` with the same text. The text, the default text and the origin
hide what the tab's password fields held and what workflows typed there, as
[replies about traffic](#credentials-in-replies) do. The `dialog_opened` event
still shows what a password field held.

`answer_dialog` (SDK: `Client::answer_dialog`, MCP: `answer_dialog`, CLI:
`answer-dialog TAB accept|dismiss [TEXT]`) accepts (OK) or dismisses
(Cancel) it. `TEXT` answers a prompt and is ignored by other dialogs;
accepting a prompt without `TEXT` answers the default text the prompt shows.
With no dialog open it is `no_dialog`. It is input like the rest: a hold or
the picker of another connection, or a person's lease, refuses it as they
refuse a click.

While a dialog is open on a tab, every other change to it, from any
connection, answers `dialog_open` before anything runs: `navigate`, `back`,
`forward`, `reload`, `stop`, `click`, `type`, `press`, `fill`,
`select_option`, `paste`, `pointer` (every gesture), `key_down`, `key_up`,
`pick_start` and workflows. Only `answer_dialog`, `pick_cancel` and closing the
tab pass. On Chromium
the page is blocked, so reads that need it (`snapshot`, `screenshot`,
`response_body`, `scripts`, a workflow's `wait` and `assert`) fail at once with
`dialog_open` instead of hanging; tab info, the tab list, console and
network still work. A hosted workspace's reads go to the host, which
decides: the service refuses only changes. A dialog the page opens on its
own (a timer, its load) counts the same: the next change gets
`dialog_open`, and a subscriber gets `dialog_opened` and later
`dialog_closed` events. A dialog the person closes, a new document, or the
page going away ends it. A tab with a dialog open is not unloaded when idle.

Chromium needs no setup and sees a call that opens a dialog end at once,
even though the browser holds back its own reply. `beforeunload` shows up
after a navigation, reload or history step away from a page that set a
handler and had a click, as in a browser. A host declares `dialogs`: it
reports `dialog_opened` and `dialog_closed` events, answers the call that
opened a dialog with the error `dialog_open` after the `dialog_opened`
event, and runs `answer_dialog`. A host that doesn't declare it answers
`unsupported`. Hosted WebKit declares it for `alert`, `confirm` and `prompt`;
it leaves a page with a `beforeunload` handler without asking. Frames other
than the main one are not distinguished: a dialog from an iframe counts for
the tab.

### Downloads and file pickers

Chromium, Firefox, and the WebKit workspaces of agents that the Mac app hosts,
report the `downloads` and `file_picker` capabilities. Their downloads and file
inputs ask a workspace's attached apps. With no app attached, both are refused
and the tab stays usable. WebKit then shows an attachment that it can, such as
a text file, as a page. Folder inputs
(`webkitdirectory`) and `showOpenFilePicker()` are refused. The
[`upload` command](#native-controls-and-pasting) still sends bytes directly
to a file input.

`attach_app { session? }` returns `done` and opens a dedicated connection
for one workspace. The owner names a session. Its host and app grants can
omit the session or name their own. Agent and tab grants cannot attach.
An engine without either capability
answers `unsupported`. The SDK exposes `AppHost::attach` with the `browser`
feature. On v4, the connection carries app events on the attach request's
stream ID.

- `app_requested { request, tab, origin, want, expires_in_ms, by_person }` asks
  the app. The origin belongs to the requesting frame. An opaque origin is
  `"null"`. The two values of `want` are `{ kind: "download", url, filename }`
  and `{ kind: "files", multiple }`. The URL, filename and origin hide
  passwords copied from the page. Treat the filename as untrusted display text.
  `by_person` says whether a person had taken the tab over when its page asked.
- `answer_app_request { request, answer, share_path? }` and `detach_app` are the only
  operations on an attached connection. An answer is `{ kind: "save", path, replace }`,
  `{ kind: "files", paths }` or `{ kind: "refuse" }`. The first valid one
  returns `done`. Paths are absolute on the service's machine.
  Picks name existing regular files. An invalid answer returns
  `bad_request` and leaves the request open. An ID that is closed, late or
  belongs to another workspace returns `unknown_request`.
- `app_request_ended { request, reason }` carries `answered`, `refused`,
  `timeout` or `cancelled`. An unanswered request expires after two minutes.
  A new main document, a closed tab, a crash, the workspace ending or the
  last app disconnecting cancels it. A picker also ends when its frame goes
  or loads another document. Revoking a grant cancels open requests
  only when it removes the last app. The workspace sees a refusal in
  either case where the last app goes away. An agent's `upload` to a tab
  cancels the tab's open pickers, and the workspace sees no refusal.
- `app_download_ended { request, saved }` comes once for each download that an
  app approved: it is at the path of the answer, or it failed, also because
  the browser or the workspace ended. In the moment between the file's arrival
  and a crash of the browser, a saved file can count as failed. Every connection opened with `attach_app`
  gets it. A service that leaves `by_person` out of `app_requested` does not
  send it.
- `detach_app` ends the connection's part as an app and keeps it open for
  `app_download_ended`. Open and new requests are up to the other apps, and
  without one they are refused. The SDK calls it `AppHost::stop_answering`.

A download needs an open tab. Both `open_tab` and `navigate` say the address
started a download and return `navigation_failed`. Of those two calls,
only `navigate` on an existing tab asks the app.

A download link whose page or frame is gone before the server answers asks
nobody and sends no event, as Chromium does not report such a download. The
service stops it and removes its file. It looks for these at growing
intervals for about 20 minutes after a page or frame goes or the last app
disconnects, and longer while it finds one. After a disconnect it first lets
the approved downloads end. The file of a download that begins later can stay
until the service looks again, or the workspace ends.

An approved download is saved once complete and can finish after the tab
navigates or closes, or the last app disconnects, until the workspace ends.
An existing file is replaced only with `replace: true`. Another volume gets
the file under a temporary name first, so the chosen path never holds a part
of it. A service that is killed during that copy, or a drive that does not
respond while the service stops, can leave the temporary file.

A volume without hard links, such as exFAT, has no single step for a new
file: its name first holds an empty file for a few milliseconds. A kill at
that moment leaves the empty file, and a file that another program puts in
its place is overwritten.

On macOS, saved downloads carry the quarantine attribute on volumes that
support it. On Windows, saved downloads currently lack the
`Zone.Identifier` stream.

Workspace subscribers get `file_activity { tab, activity, outcome }`.
`activity` is `download` or `file_picker`. `outcome` is `no_app`, `refused`
or `timeout`, `finished` for a saved download, or `failed` for one that
broke off or could not be saved. The call that caused the activity or the
tab's next agent call carries the same fields in a `file_activity` notice.
The CLI and MCP print it.

`list_downloads` returns `downloads { downloads }`, the workspace's latest 64,
oldest first, and starts no browser. Each has an `id` that grows, the `tab`
whose page began it, and a `state`: `asked`, `saving`, `finished`, `no_app`,
`refused`, `timeout`, `cancelled` (its page went first) or `failed`. A download
is listed once the browser reports it, a moment after the click. The list
goes with the workspace, and a shared-tab grant cannot read it. Use
`clast-browser downloads`, MCP's `downloads` or the SDK's
`Client::list_downloads`.

The local path stays with the app unless it shares it: `answer_app_request`
takes `share_path: true` with a `save`, and the SDK calls that
`AppHost::save_for_agents`. A `finished` download then has its `path`, on the
service's machine. No other state shows one, and neither does the list that a
feature or app grant reads. An older service ignores `share_path`, saves the
file and has no `list_downloads`.

An agent never answers for the app, and none of its calls wait for the answer.
Without an app a download is refused at once, also in a private test workspace
(`--unattended`). Saving without an app would need an authorization policy of
its own, which does not exist.

WebKit differs in three points. A download loads nothing until its answer, so
a server that waits too long can end it. It leaves nothing to look for when
its page went first. And the app that hosts the tabs saves the file, so an
approved download fails when that app quits.

Firefox leaves nothing to look for either: it reports a download that begins
after its page went, and the service ends it then. [Its own page](firefox.md#downloads-and-file-pickers)
names what a file input's page can notice there.

A host that declares `downloads` or `file_picker` first gets `apps_attached
{ attached }`, and again after each change. Only then does it report
`app_requested { request, origin, want, by_person }` for a tab, with a number
of its own and without what the tab's password fields held. Apps see
`by_person` only while a person also has the tab. `answer_app_request { request,
answer }` is the answer, `refuse` also when nobody gave one. The host says
that the page that asked went with `app_request_withdrawn { request }`: a
question without an answer is then over and gets `refuse`, and a download an app
said yes to goes on. It says what became of a file with `file_activity
{ activity, outcome, request? }`, which also ends the question of a download
that broke off. The service ends a
tab's open questions when the host reports a new document, a crash or the
tab's end, and ends all of them, and the downloads, when the host goes.

### Holding keys

`key_down` presses one key and leaves it down; `key_up` releases it (SDK:
`Client::key_down`/`key_up`, MCP: `key_down`/`key_up`; the CLI has no such
commands, as each invocation is its own connection and ends its hold). A key is a letter, a digit, a named key or a modifier (`Alt`,
`Control`, `Meta`, `Shift`). A held modifier applies to the keys pressed
after it, so `Shift` then `a` types `A`, and to later clicks and pointer
input. A key already held, a key not held
and a key that with the held modifiers makes a refused chord (copy, cut,
paste, `Shift` with a digit) are `bad_request`.

The connection that holds a key owns the tab's input until its last key goes
up. Other connections' `click`, `type`, `press`, `fill`, `select_option`,
`paste`, `key_down` and `key_up` on the tab, and workflows' input steps, answer `input_busy` before
anything runs; reads still work. A hold ends after 30 seconds without
`key_down` or `key_up` from its holder, when the holder disconnects, and when
a person takes the tab (the keys are released first, then the lease starts).
Arming the element picker releases the tab's hold too, and while it runs any
connection but the one that armed it, or that holds the tab with `takeover`,
answers `picker_active`; a pick ends on a click, a cancel or a navigation.
Chromium and hosted WebKit hold keys. A host does when it declares
`key_hold`; otherwise, and on Firefox, both calls answer `unsupported`. Hosted
WebKit also releases held keys when the tab's view moves into or out of a
window, as when you show another tab; a later `key_up` of such a key succeeds.
Its held keys are the tab's own: other tabs and your typing never see them,
and a Control-click reaches the page without opening a menu on your screen.
Workflows have no key hold step.
A pointer button held with `pointer` `down` ([Pointer](#pointer)) is part of
the same hold: it keeps the tab's input with the connection, shares the 30
second deadline and is released with the keys.

### Showing a tab

The visible shell shows one tab at a time, but agents can act in all of
them: several agents can click, type and drag in different tabs of one window
at once. Input to a tab that is not on screen does not show it, and the
person's tab, window and focus stay as they are. From its first input on,
such a tab runs at full speed out of sight until it is shown, sleeps or
closes. An agent's action restarts the tab's idle clock.

A sleeping tab is not woken for input (`click`, `type`, `press`, `fill`,
`select_option`, `paste`, `upload`, `pointer`), which answers `view_not_mounted`: take a
snapshot, which wakes it and gives fresh refs, then retry. When the person
switches to or away from a tab in the middle of an agent's drag, the button is
released and the drag answers `interrupted`.

`select_tab` (SDK: `Client::select_tab`, MCP: `select_tab`, CLI: `select TAB`)
only decides what the person sees. It asks the shell
to show the tab, waking it first if it sleeps, and returns once its view is
in the window. The app is never activated and keyboard focus stays where
the person left it. The service refuses it with `under_human_control` while
the person holds any tab of the workspace, and with `picker_active` while a
picker is armed in one: it does not know which tab the shell shows, so it
leaves the window alone while the person is busy with any. A takeover or
pick that starts while a selection waits for the shell waits for it, so no
selection switches tabs after the person took control. A selection that
arrives while a takeover or pick still waits for an agent's call answers
`busy`. If the shell
does not mount the tab within 5 seconds the call answers
`view_not_mounted`. A host declares `select_tab`; Chromium and hosts that
don't answer `unsupported`, and those hosts' sleeping tabs still wake for
input.

## Pointer

`pointer` (SDK: `Client::pointer`, MCP: `pointer`, CLI: `pointer TAB REF
GESTURE [--border] [--frac] [--observation ID]`, workflow step `pointer`) sends mouse input at
points inside an element, named in the element's own frame:

```json
{
	"op": "pointer",
	"tab": "t1",
	"ref": "e3",
	"unit": "frac",
	"gesture": {
		"kind": "drag",
		"path": [
			[0.1, 0.1],
			[0.5, 0.5]
		]
	}
}
```

- Gestures: `click` and `hover` at `x`, `y`; `drag` along a `path` of 2 to
  256 `[x, y]` points (press at the first, release at the last, with moves
  at most 8 CSS px apart between them, unless that would take over 1024
  moves: then each segment gets its share and steps grow); `wheel` at `x`, `y` by `delta_x`,
  `delta_y` CSS px; `scroll_into_view`, which sends no pointer event.
- `origin` is `content` (the default: inside borders and padding, the
  drawing area of a canvas) or `border` (the box an element screenshot
  shows). `unit` is `px` (CSS pixels, the default) or `frac` (0 to 1 of the
  box). (0, 0) is the box's top left corner.
- The service reads the element's geometry when the call runs, scrolls the
  point into view, maps it to the viewport and checks that the element is
  what the pointer hits at every point it names. It refuses before any
  pointer event (the page may have scrolled) with `outside_box` (outside
  the box, or outside the viewport once scrolled), `covered` (the message
  names the covering element), `transformed` (the element or an ancestor
  is rotated, skewed, scaled or in 3D, or on a motion path; a translation
  is fine) or `in_frame`. A point on the box's far edge (`frac` 1) is
  moved half a pixel inside.
- Before pressing or scrolling, the points are mapped again in the page as
  the pointer's move left it: an element a hover style moved is followed,
  and one that a hover popup covers fails with `geometry_changed`, since
  the move ran. A mouse drag then checks the element after the press and after
  every move but the last; when it moved, resized or changed shape, the
  button is released where the pointer is and the call fails with
  `geometry_changed`.
- The reply names the input path (`cdp`: Chromium's trusted input events;
  `native`: mouse events the visible shell sends straight to the tab's page
  view, which the page sees as trusted), and so does the message of every
  pointer-specific refusal. Held modifiers ([Holding
  keys](#holding-keys)) apply. Canvases get a ref in snapshots so they can
  be targeted.
- A host declares `pointer`; one that doesn't answers `unsupported`. Hosted
  WebKit (the visible shell) sends pointer gestures as native AppKit mouse
  events to the page view, never through the window
  server: the person's cursor, frontmost app and key window stay put. The
  service drives the gesture one host call per event, so a takeover stops
  it between two events. A hover reaches the page while the shell's window
  is not key, and the page sees `buttons` 0 for it and 1 during a press,
  whatever the person's own mouse does. An HTML drag (`draggable`) runs in
  the page view alone, from `dragstart` to `drop` and `dragend`, with its data
  off the person's drag pasteboard. A new document ends it. While the person
  holds their button in a page, where they may start a drag, an agent's move
  with the button down waits up to 3 s. A drag that cannot go on fails with
  `interrupted`, with the button released; a drop the page does not confirm
  within 5 s answers `outcome_unknown`.
  A host also declares `pointer_hold` to support `down` across calls.
  Hosted WebKit needs unit page zoom for pointer input and element
  screenshots. Its screenshots can capture elements up to 4,096 pixels a
  side and about 8.4 million in all, and full pages up to 14,400 pixels a
  side and about 33.5 million in all. A page that overflows the view, or an
  element that is not all in view, is captured without scrolling or resizing
  the page, at one pixel per view point, so on a Retina display its image is
  half the scale of a viewport screenshot. No image
  may be larger than 44 MiB. A screenshot WebKit cannot take answers
  `unsupported` with the reason or limit.
  Wheel turns scroll at the placed point, including
  inside an `overflow` scroller, with deltas rounded to whole CSS pixels.
  Placement scrolls the element into view as the browser would, keeping
  `scroll-padding` and `scroll-margin`, then each scrollport, innermost
  first, and the page that still clips a point. A point still on screen
  but clipped (by `overflow: clip`, say) answers `covered`.
  Pointer input is lease-blocked and checked for holds and the picker like
  `click`.
- A takeover or a `pick_start` on the tab stops a running drag after the
  event in flight: the button goes up where the pointer is, before the
  person's lease or the picker starts, the rest of the path never runs, and
  the drag (or its workflow step) fails with `interrupted`. It may have had
  partial effects; take a new look before retrying. A disconnect drops the
  drag the same way. Click, hover, wheel and scroll are single actions and
  still finish. On hosted WebKit the release is queued to the shell ahead
  of any later call, and an HTML drag stopped this way ends without a drop.
- Points read off an element screenshot: on Chromium and hosted WebKit,
  `screenshot` of a ref (SDK `screenshot_of(tab, Area::Element(ref))`, MCP `screenshot` with
  `ref`, CLI `screenshot TAB FILE --ref REF`) captures the border box at
  CSS scale and replies with `element`: `scale` (image px per CSS px, 1),
  `content` (the content box inside the image, in image px) and an
  `observation` id. Image pixel `(x, y)` is the point `(x / scale, y /
scale)` with `origin: border`, or `((x - content.x) / scale, (y -
content.y) / scale)` with `origin: content`. Pass the id as `pointer`'s
  `observation` (SDK `pointer_observed`, CLI `--observation ID`): when the
  element's frame no longer matches it (resized, new borders or padding,
  another tab, ref or page revision), the call fails with
  `geometry_changed` before any scroll or event. Scrolling the page or
  moving the element, by layout or a translation, keeps the observation
  valid. Older hosts can return the PNG without `element`. Rotated, skewed,
  scaled or framed elements have no `element` mapping. Workflows take no
  observation.
- `down`, `move` and `up` (at `x`, `y`) hold the left button across calls.
  `down` presses it and leaves it down, `move` moves the pointer (a drag
  segment while the button is down, a plain move otherwise) and `up` moves
  there and releases it; `move` and `up` may name another ref than `down`,
  and each point gets the same checks and refusals as any gesture. The
  button joins the tab's hold like a held key ([Holding
  keys](#holding-keys)): the connection that holds it owns the tab's input
  and others get `input_busy`. A second `down`, an `up` with no button down,
  and a `click`, `hover` or `drag` while the button is down are
  `bad_request`. The button goes up where the pointer is, together with any
  held keys, after 30 seconds without input from its holder (a `move` or
  `up` counts), when the holder disconnects, and before a takeover's lease
  or a pick's picker starts. A held move or release goes directly to its
  mapped point. An `up` that opens a dialog ends the hold too: if its move
  opened it, the button goes up once the dialog is answered, and on hosted
  WebKit an HTML drag then ends without a drop. On hosted WebKit, detaching
  the view releases its button and held keys.
  A later move that expected it held answers `interrupted`. If the host
  disconnects with a possible press, the service asks the replacement host
  to release it before reopening the tab. Held modifiers apply on Chromium.
  The CLI refuses `down` and `up` (its connection ends with the command and
  would release the button), and workflows refuse all three before any step runs:
  a button left down would outlive them.

## Workflows

A workflow (SDK: `Client::automation().workflow`, feature `automation`) runs ordered steps on one tab in one
request and stops at the first that fails, unless that step has
`"optional": true`:

```json
[
	{ "step": "navigate", "url": "http://127.0.0.1:8000/workflow.html" },
	{ "step": "type", "selector": "#who", "text": "Ada" },
	{ "step": "click", "selector": "#save" },
	{ "step": "wait", "visible": { "selector": "#done" }, "timeout_ms": 3000 },
	{ "step": "assert", "text": "Saved Ada" }
]
```

Save the array as `steps.json` and submit it to a tab in your CLI workspace.
Use `clast-browser open` to get a tab ID if you need one.

```sh
clast-browser workflow --file steps.json --tab t1
clast-browser workflow - --tab t1 < steps.json
```

The CLI also accepts `--file -` for standard input. To supply secrets, pass an
object with the `steps` array and a `secrets` object, for example
`{"steps":[{"step":"fill","selector":"#who","secret":"name"}],"secrets":{"name":"example"}}`.
Use a private file or pipe for real secret values.

The CLI prints a JSON workflow report with the passed count, extracts,
final tab state and evidence handles. A failed required step exits with status
1 and still prints the report, including `failed` and any `not_executed`
steps. Invalid input exits before any step runs. The separate `run NAME`
command replays a [saved workflow](#saved-workflows).

- `click`, `type`, `fill`, `press`, `paste`, `select_option` (with `option`,
  a value or label), `pointer` and `extract` take a `ref` from the tab's latest
  snapshot or a CSS `selector`, which must match exactly one element when
  the step runs (it gets a ref in the same series as snapshot refs). No
  match fails the step with `no_match`, several fail it with
  `ambiguous_match` before any input; a selector that does not parse fails
  it with `bad_request`. Conditions (`visible`, `gone`) check the first
  matching element. `press` and `paste` may omit both to act in the
  focused element.
- `type`, `fill` and `paste` send `"secret": name` in place of `"text"` to
  type a value from the workflow's `secrets` (SDK:
  `Client::automation().workflow_with_secrets`, MCP: the `secrets` argument; at most 16,
  each 1 to 4096 bytes). A step naming a secret the workflow lacks is a
  `bad_request` before any step runs. Once a workflow has secrets, the
  service replaces each value with `[secret]` in its reply (errors, extracted
  text, URL and title), in its snapshot evidence (also when fetched later),
  and in the workspace's events (URLs, titles, dialog messages) while it runs
  and for 2 s after. It captures no screenshot. Conditions still check the
  page itself, so `wait` and `assert` can test for an echoed value, unless a
  password field held it too and the session's snapshots hide that.
- The tab's `console`, `network`, `network_messages`, `request`, `response_body`,
  `scripts` and `inspect` replies redact the values until the tab closes, as its
  logs keep them. A workflow with
  secrets on a tab being recorded answers `busy`, and so does
  `chromium_record_start` while one runs there. Direct calls such as
  `snapshot` and `screenshot` show the page as it is: a filled text field
  shows its value.
- A value is found as typed, with whitespace runs collapsed, JSON-escaped
  (as snapshots quote it), percent- or form-encoded (as a GET form puts it
  in a URL), and where a snapshot or the engine cuts it off: a start of it,
  4 characters or more, that ends a quoted string, a parameter or a line, or that the
  engine's ` …` clip mark follows. Text that keeps repeating a value's start,
  past a fixed amount of matching, is replaced whole by `[secret]`. Collapsed
  whitespace is JavaScript's `\s`, as WebKit's snapshots use it. A start of 1
  to 3 characters stays, and
  so does a value the page shows any other way (HTML entities, base64,
  another case) or in a binary response body.
- `sleep` waits `ms` (at most 5000). `extract` reads the names and values in
  the element and what it contains, one per line, into the reply's
  `extracted` as untrusted page text. It leaves out what a frame inside the
  element shows; for an element in a frame, the text carries the frame's
  origin. One workflow's extracts return at most 256 KiB together, and the
  one that reaches that is marked `truncated`.
- `wait` checks its condition every 100 ms until it holds, for `timeout_ms`
  (default 5 s, at most 60 s), then fails with `timeout`. The deadline also
  bounds each check. A check that fails because the page is navigating (a
  stale ref or a document that changed mid-check) counts as "not yet", so a
  wait can span a navigation. `assert` checks once and fails with
  `assertion_failed`.
- A step that names its element by selector looks it up again, for up to 5 s,
  when the page changed documents before the step sent it any input. Once
  input may have reached the page the step fails with `stale_ref` and is not
  repeated, and so does a step given a ref of the old document.
- Conditions: `text` is part of a name or value in the tab's snapshot (what a
  person reads, not the roles and attributes around it), or the element named
  by `visible` is attached, has a size and is not hidden by CSS, or `url` is
  part of the tab's URL, or the element named by `gone` is not visible (no
  match, hidden, or its ref's document is gone). A missing element is not
  visible. A part of the mark `[secret]` is no text: only a check for all of it
  finds a hidden value. In a session made with `--show-revealed-passwords`,
  `text` finds the values that its snapshots show.
- An optional step that fails is listed in the reply's `skipped` with its
  error, and the workflow goes on. It still stops when a person takes the
  tab, the tab closes, a dialog opens, or the deadline passes.
- A whole workflow has 120 s. The deadline is checked before each step and
  ends waits and sleeps; the step that meets it fails with `timeout`.
- Steps decode strictly: a field the step does not take, or both `ref` and
  `selector` (or two conditions), is a `bad_request`. So is an empty
  workflow, one over 64 steps, or a longer wait or sleep; then no step runs.
- Each step takes the tab only while it runs. Under `--max-loaded-tabs`,
  another call of the same workspace can unload it between steps; the next
  step loads it again and the reply carries the `reloaded` notice.

The reply is compact: how many steps passed, the failed step's position
(from 1) with its error code, the positions of the steps after it that never
ran (`not_executed`), skipped optional steps, extracted text, the tab's final
URL and title, and handles to
a snapshot and a viewport screenshot taken after the last step that ran
(within 10 s, so a hung page does not hold the reply). The client fetches
them (`Client::automation().evidence`, MCP `evidence`) only if it wants them. Handles
belong to the workspace: another workspace's fetch answers
`unknown_evidence`, as does any handle after the workspace's browser context
was replaced (idle exit or crash). Each workspace keeps its newest 16 items,
at most 32 MiB in all.

## Saved workflows

An owner picks a passing part of a recorded run and saves it as a workflow
that replays without an agent, so repeated checks cost no model calls
(SDK: `Client::automation().journal_save` and `run_saved`, feature `automation`, both with the owner
token, as a saved file holds another session's URLs and actions; a workspace
token is `forbidden`):

```sh
clast-browser journal show w2 --json             # find the event ids
clast-browser journal save w2 --from EV1 --to EV9 --name checkout   # [--force] to replace
clast-browser run checkout --var value_1=Medium                    # in a workspace of its own
clast-browser run checkout --session w2 --var value_1=Medium [--tab t3]   # no --tab: a new tab
```

`journal save` reads the session's retained events from `--from` to `--to`
(both included) and writes `<state-dir>/workflows/<name>.json` (directory
0700, file 0600; the name is 1 to 64 of `a-z`, `0-9`, `_` and `-`, not
starting with `_` or `-`). It prints the path, the step count and the
variables and secrets a replay needs. It keeps nothing the journal does not
hold: typed values and select options stay `{value_N}` variables, and
`[secret]` values become `secret_N` references.

```json
{
	"version": 1,
	"name": "checkout",
	"source": { "session": "w2", "from": "EV1", "to": "EV9" },
	"variables": ["value_1"],
	"secrets": [],
	"steps": [
		{ "step": "navigate", "url": "http://127.0.0.1:8000/shop.html", "post": { "url": "http://127.0.0.1:8000/shop.html" } },
		{
			"step": "select_option",
			"candidates": [{ "test_id": "size" }, { "role": "combobox", "name": "Size" }],
			"option": "{value_1}",
			"post": { "visible": [{ "css": "#buy" }] }
		},
		{ "step": "click", "candidates": [{ "css": "#buy" }] }
	]
}
```

- Steps are today's workflow steps, with `candidates` in place of `ref` or
  `selector`, plus `back`, `forward` and `reload`. A candidate is a
  `test_id` (the page's `data-testid`, `data-test` or `data-cy`; saved only
  when it has no whitespace and fewer than 64 characters, since the engine
  collapses and cuts what it records), a `css`
  selector, or a `role` with its exact `name` (found in a fresh snapshot of
  the tab), in that order. The journal's records give the candidates; a step
  whose target has none makes the save fail, naming the event.
- A step's `post` is what must hold before the next step: the page URL of
  the next event when it acted on a page (the URL must contain it), else an
  element of the next event's target is visible (at least one match: that
  the target is the one element is for the step that acts on it to judge).
  The last step takes it from the first retained event after `--to` on the
  same tab, if any. A navigation's own URL is never one, as it says where the
  page goes. When the journal shows the next event acting on another element
  than this step did (its target's `ref` or the event's `revision` differs),
  the post is `{ "visible": [...], "another": true }`: the match must not be
  the element the step acted on, and that holds in place of a URL post when
  the URL stayed the same. So a wizard whose pages share a test id at one URL
  waits for the next page's button instead of clicking the same one twice,
  while a step that acted on the same element again (an Add button pressed
  twice) waits as before. A candidate whose first match is still the acted
  element does not count, even if it matches more.
- Save converts `navigate`, `open_tab` with a URL, `click`, `type`, `fill`,
  `press` (only a recorded named key or Control, Alt or Meta chord),
  `paste`, `select_option`, `pointer` (not `down`, `move` or `up`), `back`,
  `forward`, `reload`, `set_viewport` (its recorded size or reset), and the
  steps of a `workflow` event. It fails naming
  the event for anything else (`upload`, `answer_dialog`, `key_down`,
  `key_up`, picks), and for events from more than one tab. A navigation the
  journal recorded as an origin only (`journal.full_urls` is off by default)
  is saved as `"url": "{url_1}"`, one `url_N` variable per origin, which
  `journal save` lists and prints; pass `--var url_1=https://...` at replay.
  A replay that omits it stops at that step, as for any variable.
  A `wait` or `assert` for a text the journal hid is saved as
  `"text": "{text_1}"`, one `text_N` variable per check. Give it a text the
  page's snapshot shows: a value that reads `[secret]` there never matches,
  and an empty one is a `bad_request`.
  A check for `[secret]` itself, which any hidden value would pass, is a
  `bad_request` before any step runs, also in a file saved by an older
  version: save it again.
- `run` replays on one tab and answers a workflow's receipt, with the failing
  step and a snapshot. With `--session ID` it runs in that workspace (on
  `--tab`, or a new tab); without, in a workspace of its own that it ends
  after printing the receipt. Each element step tries every candidate. A
  candidate counts only when it matches exactly one element, as workflow
  selectors do. If the counting candidates name different elements, the step
  stops with `ambiguous_match` before any input; so it does when a candidate
  before the chosen one now matches several elements (a stronger locator
  became ambiguous: a page change), though a unique stronger one beside an
  ambiguous role and name is fine. If none counts it is `no_match`, or
  `ambiguous_match` when one matched several. A failed post-condition (5 s)
  stops at its step with `timeout`. A variable the call omits stops the run at
  the first step that needs it with `bad_request`, after the earlier steps ran;
  one the file does not list is `bad_request` before any step runs. Secrets
  (`--var secret_N=VALUE`) behave as a workflow's secrets do. Nothing in the
  file is rewritten, and a run follows the same holds and takeover rules as a
  workflow. The owner reads a replay's evidence with `Op::Evidence` naming its
  `session` (SDK: `Client::automation().session_evidence`); `run` prints a failed run's
  snapshot that way, as untrusted page text. A repeated key in a saved file is refused, and so is a `workflows`
  directory that is a symlink or not the service user's own. MCP exposes it
  as `run_saved` (`name`, `vars`, `secrets`, optional `tab`), owner only: it
  works for an MCP server that minted or resumed its own workspace with the
  owner token and answers `forbidden` for one given `CLAST_BROWSER_TOKEN` or
  admitted through a join. It returns the receipt and, for a failed step, the
  snapshot taken then. It takes no action id: the replay runs on another
  connection than the workspace's, so `receipt` could not find it.
- Saved files persist until you delete them: there is no retention or
  expiry. They hold what the journal holds, and so full URLs (paths and
  queries) when `journal.full_urls` is on; treat the `workflows` directory
  like the journal.
- Known limits. A step whose only candidate is a role and name can click a
  stale but unique match: another element that now has that role and name.
  Post-conditions are a URL or "the next target exists". On a single-page
  app whose framework reuses the same element for the next page, the
  recording sees one element, so the post cannot tell the page before the
  step from the page after it. Nor can it for a step recorded with a
  selector instead of a ref, which the journal keeps no ref for.

## Action receipts

A change can carry an action id the client picks, so a lost reply does not
leave it guessing whether the change ran. The request's `action` field holds
it (SDK: `Client::set_action(new_action_id())` before the call); `receipt`
(SDK: `Client::automation().receipt`, feature `automation`) looks it up from any connection of the workspace.
Changes are the ops that need a lease (navigate, history moves, stop, click,
type, press, fill, select, paste, upload, pointer, keys, dialog answers,
request rules, pick start and cancel), plus `open_tab`, `workflow`,
`add_certificate_host` and `remove_certificate_hosts`. Any other op with an
id is a `bad_request`. An id is 1 to 64 ASCII letters, digits, `-` or `_`;
use 128 random bits. The MCP server's change tools take an optional
`action` argument and its `receipt` tool looks one up; the CLI takes a
leading `--action ID` on a change and `clast-browser receipt ID`. Both
reconnect after a lost reply, so the lookup works where the reply did not.

The workspace keeps each receipt for 10 minutes from its request, and a
running one until it ends. It evicts none early: holding 4096, it refuses new
ids with `receipts_full` until some expire. An id it still holds is refused
with `duplicate_action`. Neither refusal runs anything.

A receipt is `running`, `done` (`dialog_open` when the change opened one;
`tab` names the tab a done `open_tab` opened),
`failed` with its error, `interrupted` (a gesture stopped partway),
`unknown` (the client hung up mid-call, or the host never answered; it may
have run, and the service never learns more) or `not_found`. A workflow is
`unknown` or `interrupted` when an optional step it skipped was, even if
the rest passed. A `failed` receipt says `before_dispatch` when the service
refused it before handing it on: a person's lease, held keys or an armed
picker found at the door, an open dialog, a closed tab. Checks made once
the call is under way (a workflow's step decoding, a key's name, the same
lease and hold checks repeated at the tab's input gate) leave it unset,
except for a change that a takeover refused before it started. So does any
error the engine answers, whatever its code: one engine call
can be several (a pointer's events, a fill and its check), and a
`stale_ref`, `geometry_changed` or `host_unavailable` after the first does
not say whether the rest ran. A hosted pointer gesture whose host goes away
after one of its events reached the page answers `outcome_unknown`, so its
receipt is `unknown`.

An `open_tab` that loses its client while the page still loads leaves no tab,
because nobody got its id. That is a client that hangs up, or one that cancels
the call on a protocol 4 connection. On protocol 3 a client cannot cancel, so
the open runs on while the connection stays. A tab that had opened when its
client was lost can stay listed: any client of the workspace can use or close
it.

Repeat a change without looking at the page only after such a refusal, or
after `not_found` within 10 minutes of the first try, and then with the
same action id: if the first request was only slow to arrive, the repeat
answers `duplicate_action` instead of running twice; look the receipt up
again. A receipt keeps an error's code and at most 1 KiB of its message,
redacted as the reply was for a workflow with secrets.

## Console

`console` returns what a tab logged since it opened, oldest first: `console`
calls with their level, uncaught exceptions and unhandled promise rejections.
An error the page handles with `preventDefault` is left out, and in Chromium a
rejection that is handled later goes again. In Firefox a link to another app,
such as `mailto:`, adds a warning that it was not opened. A tab keeps its
newest 1000 messages, each cut to 8 KiB, across navigations and while it is
unloaded. A browser or app that restarts begins a new log. `min_level` leaves out the levels below it.

From a shell, read the tab's log with `clast-browser console --tab t1`.
Use `--min-level debug|info|warning|error` to set the minimum level and
`--json` to get the message objects in order. The command can read the tab
after a workflow fails.

On Chromium and hosted WebKit, what the tab's password fields held (the last 256
values) reads `[secret]`, as in [replies about traffic](#credentials-in-replies).
On WebKit, and in a personal Chromium tab that it shares, the Mac app hides it, so
it never reaches the service. A session with its own Chromium made with
`--show-revealed-passwords` shows it.

Hosted WebKit records the same messages with a script that wraps the page's
`console`, because WebKit gives an app no access to it. This has limits:

- A page can tell that its `console` functions are wrapped, and can get an
  unwrapped `console` or replace the wrapped one. Logging a `Proxy` runs its
  traps. The page cannot read the log, and can add to it only what it could
  also log or throw.
- While one frame logs more than 100 messages in 100 ms, another frame's
  messages can come before them. If the page then opens a dialog, the last of
  them are missing until it is answered.
- `console.count`, `console.time` and the other timers are not recorded, nor is
  anything a worker logs.
- An exception in a script from another origin loaded without CORS, or on a
  `file:` page, reads only `Script error.`.

## Requests

`network` lists the requests a tab made since it opened, in the order they
started: method, URL, type, status and, when no answer came, the failure. A
redirect is a request of its own. A tab keeps its newest 1000 requests across
navigations and while it is unloaded. A browser or app that restarts begins a
new list.

In Chromium the script a dedicated worker starts with has the status the server
sent, so one the cache still has can read 304. Chromium does not report the
answer to one that came without the network, from the cache, a service worker, a
`blob:` or a `data:` URL. Its entry follows the worker instead:

- One from a `blob:` or a `data:` URL reads `200` as soon as the worker has it.
- One from the cache or a service worker reads `200` once its first run ended,
  with or without an error in it, and is `pending` until then. A service worker's
  answer with another status from 201 to 299 reads 200 too.
- One from the cache or a service worker reads `failed` when the worker ended
  without a report that the script ran. That is what a script that did not load
  looks like, such as a 404 from the cache. A worker that ends in its first
  moments can look the same.

When the page ends a worker, or leaves, before the script arrived, Chromium may
report no answer. The script then reads `failed` as well, but only once Chromium
has cleaned up the worker, which can take 20 seconds or more after the page left.
Until then it is `pending`. One from a `blob:` or a `data:` URL whose worker
ended in its first moments can stay `pending` for good, also if it ran.

While a tab has request rules, a script that the cache checked with the server
reads 200, not 304. When a rule or the cache answers with a redirect, the entry
has the last status and the redirect's target is not listed.

Hosted WebKit lists them too. The page cannot see or change that record. WebKit
does not report WebSockets, `data:` URLs, what a page takes from its memory
cache, or a request it blocks before sending. A load from its disk cache can be
missing, lack its status or leave out its redirects, and a request the page
cancels before an answer came stays without a status.

`request` (SDK: `Client::inspect().request_details`, CLI: `clast-browser request TAB ID`)
takes an id from `network` and returns what that request sent and got back:

- the request and each redirect it followed as `steps`, each with its URL, path,
  decoded query parameters, request and response headers, and status;
- each step's request body: a form as fields, JSON and other text as text. The
  service keeps the first 64 KiB, `max_bytes` cuts further, and a cut body says
  `truncated`. A binary body, a body with a file in it and one over 1 MiB show
  only their type and size;
- the response and finish times, and the script position that started the
  request, when known.

Available in Chromium and hosted WebKit. A tab keeps 8 MiB of details. Older
requests stay in the list after their details expire. Chromium leaves out
requests from out-of-process frames and workers.

WebKit reports the request headers and inline body that its resource load
delegate receives. Cookies added by the network process can be absent, and a
streamed body may have only a type or size. WebKit supplies response headers,
including `Set-Cookie` when available, and leaves out the initiating script.
Cached loads can also lack the original headers, body or timing.
Unloading a WebKit view drops its details and keeps its request list.
`response_body` in hosted WebKit reads what WebKit itself still holds, without
a new request: the original bytes of the tab's current document, and its
scripts, style sheets, images, fonts and media. The page cannot see or change
those, and Web Inspector is not used, so the person's own inspector stays as it
was. It does not return the response of a `fetch` or XHR, a request of a
document that is gone, anything a frame inside the page loaded, a load that
failed or has not finished, or a page restored by back or forward from WebKit's
cache; those answer that the body is not
available. A reply on a large page costs a copy of the page's cached resources,
and one that WebKit already freed is also not available. The text is hidden as
in Chromium.

`network_messages` and `scripts` return `unsupported` in hosted WebKit. The
resource delegate supplies no WebSocket frames, and a script's source comes only
as a response body, without the list of inline, removed or dynamic scripts that
Chromium reports. WebKit's in-process inspector testing API shares debugger
state with the person's inspector, so it is not used.

### Requests since an action

`network` takes these filters, on every engine that lists requests except for
`since`:

- `since` (Chromium and hosted WebKit): only what started after a point.
  Chromium also includes older WebSockets and event streams that had messages
  after it. The point is the `cursor` of an
  earlier `network` or `network_messages` reply, or the
  [action id](#action-receipts) of a change in the same tab, which stands for
  the moment before the change ran.
- `resource_type` (MCP and CLI: `type`), such as `document`, `fetch`, `xhr` or
  `websocket`, and `method`, in any case. The SDK applies these two to the reply;
  the protocol has no field for them.

`since` means "after", not "caused by": a page's polling and analytics show up
next to what a click sent. On Chromium each entry names the script position that
started it, when known, which helps to tell them apart. A request can also start
some time after the click returns, so ask again if it is not there yet.
WebKit can report a cached load only at completion. A `since` reply leaves
such an entry out when its start is unknown and marks the record incomplete.

The list never leaves something out silently:

- `navigated`: the document the point was taken in is gone. The list then has
  what came after the point from both documents.
- `dropped`: how many requests after the point are no longer kept. A tab keeps
  its last 1000, and open connections before others. When an older connection
  with messages after the point is gone, the count is at least 1.
- A cursor of another tab, or from before the tab's browser slept or restarted,
  answers `unknown_cursor`. So does an action that has no receipt any more or ran
  in another tab.

### Rules for requests

A rule answers, stops or changes the requests of one tab that match it:

```sh
clast-browser request-rules t1 add '{"url":"*/api/users","action":{"mock":{"status":503,"body":"down"}}}'
clast-browser request-rules t1 add '{"url":"*.png","action":"block"}'
clast-browser request-rules t1 add - < save-rule.json   # keeps a token off the command line
clast-browser request-rules t1                          # r3  modify  POST http://127.0.0.1:3000/save ...
clast-browser request-rules t1 remove r3
clast-browser request-rules t1 clear
```

```json
{
  "url": "http://127.0.0.1:3000/save",
  "method": "POST",
  "action": {
    "modify": {
      "set_headers": { "x-test": "1" },
      "remove_headers": ["x-old"],
      "body": "{}"
    }
  }
}
```

MCP's `request_rules{tab, add, remove, clear}` takes the same rule, an id or
`"clear": true`, and lists the rules without any of them. A change takes an
[action id](#action-receipts) in both, a list does not. The SDK has
`automation().add_request_rule`, `remove_request_rules` and
`list_request_rules`; the operations are `add_request_rule`,
`remove_request_rules` and `list_request_rules`.

- **Where:** only in a [private test workspace](#unattended-runs), else
  `forbidden`. Chromium only: an engine without the `request_rules` capability
  answers `unsupported`.
- **Match:** `url` is the whole `http` or `https` URL without its fragment. `*`
  stands for any text, also none, and `?` is itself. `method` is optional, its
  case does not matter. The newest rule that matches applies, alone; every other
  request goes on as usual. A rule applies to requests sent after it was added:
  for those of a page's first load, open a tab without a URL, add the rule, then
  navigate. The list's `matched` counts the requests a rule was chosen for.
- **Actions:** `mock` answers with a status from 200 to 599, headers and a text
  body. `block` fails the request with `ERR_BLOCKED_BY_CLIENT`, which `network`
  lists as `failed (inspector)`. `modify` sets or removes headers or replaces the
  body. A `modify` rule names its origin without `*`, so it changes no request to
  a server it does not name, and with a body also its method.
- **Lifetime:** rules belong to the tab, not to its page: they stay through
  navigations, an idle unload and a browser sleep until removed, and reach no
  other tab, popups included. A change to an unloaded tab does not load it.
  Before a tab with rules is closed or unloaded its page is left for a blank
  one, a question whether to leave answered with yes, so that the last requests
  of the page (`sendBeacon`) meet the rules too. A page that does not leave
  within 3 seconds closes as it is, and on a loaded machine Chromium may still
  let one go. A page that sends such a request and closes itself at once gets it
  past them.
- **The first rule** of a tab waits for a page or frame that is about to show,
  so that it applies there too. When a page stays too busy for that, the call
  fails with `timeout` and adds nothing.
- **Reach:** the page, its frames and its dedicated workers. WebSockets, shared
  workers and CORS preflights are not covered. Where a frame from another site
  has a process of its own, it can send requests past the rules in two short
  moments: as it is removed or its page is left or closed, and just after it
  navigates to the page's own site. Chromium holds no requests of it then. While
  a tab has rules all its requests bypass service workers, which could answer
  before a rule does: one that no rule matches then reaches the server instead
  of a worker's cache. A page loaded or a dedicated worker started meanwhile goes
  on passing them by until the page loads again. So can the first page after a
  crash when the rules went while the page had crashed.
- **Redirects:** each request of a redirect is matched on its own URL. Headers a
  rule set do not follow to the next one. A replaced body does when the redirect
  keeps the method, but only within the rule's origin: a redirect that would send
  it to another one fails. That holds while the tab is open and the frame that
  sent the request is there. Chromium lets a `keepalive` fetch or a beacon outlive
  them and then follows its redirects unchecked, so put no credential in a body
  whose server may redirect elsewhere.
- **Cross-origin mocks** need the CORS headers a real answer would.
- **Refused** with `bad_request` before anything applies: another scheme, a user
  name or fragment in the URL, cookies and other headers only the browser sets
  (`host`, `origin`, `content-length`, `sec-*`, ...), a header value over 4 KiB,
  a body over 256 KiB, and more than 32 rules on a tab.

Replies about rules show header names and body sizes, never values, and the
journal records only that a rule was added or removed. A request's details show
the headers as they were sent and the body as the page gave it. Credentials are
hidden there as always, by the names of headers and fields: a token under a name
that does not say so shows, whether the page or a rule set it.

### WebSocket and event stream messages

WebSockets are entries in `network`, and they and event streams show how many
messages they had. `network_messages` (SDK: `Client::inspect().network_messages`, CLI:
`clast-browser network-messages TAB ID`) returns the newest ones, oldest first:
for a WebSocket in both directions, for server-sent events with the event's name.
`limit` (default 50, at most 500) and `max_bytes` for all texts together (default
64 KiB, at most 1 MiB) bound the reply, and `left_out` counts what did not fit.
`since` works as above. To read what a connection in a `since` list sent and got,
pass the same `since` again: the list's own `cursor` is the moment of that reply,
after those messages.

A tab keeps 4 MiB of messages, and the first 64 KiB of each; the oldest go first,
and `dropped` counts them. Binary messages show only their size. Chromium only;
other engines answer `unsupported`. An event stream that a page reads with
`fetch` instead of `EventSource` has no messages here.

## Scripts

`scripts` (SDK: `Client::inspect().scripts`, CLI: `clast-browser scripts TAB`) shows the
code a page runs. It has three forms:

- Alone, it lists the page's scripts: id, URL, size, whether one is inline or a
  module, and the source map it names.
- With `search`, it finds that exact text in all of them, or in one `script`,
  and returns each place with about 80 characters on both sides. A bundle on one
  line gives an excerpt, not the line.
- With `script` (an id), it returns the source from `line` and `column`, cut at
  `max_bytes` (default 16 KiB, at most 1 MiB), and says where to read on.

Lines and columns count as in the script position that `request` names, so that
position can be read directly. For an inline script they count from the top of
its document, or from 1:1 when its place there is not known: the page made it
(an added tag, `eval`), or the browser had freed it before the first read.
An id holds until the page loads another document.

A reply lists 100 scripts or shows 20 matches unless `limit` asks for up to 1000
or 100, and `omitted` counts the rest. A read ends after about 8 seconds or 64 Mi
characters of source; `unread` then counts the scripts not read to their end.

Reading neither pauses the page nor sends a request: a `debugger` statement is
skipped, and a source map is named, not loaded. A tab frozen while idle wakes, as
for every read that needs the page. Chromium only; other engines
answer `unsupported`. The list leaves out:

- scripts of workers and out-of-process iframes;
- WebAssembly;
- a script that ran once, whose code the browser freed, and that is no longer in
  a `<script>` tag of the main document.

## Site brief

`site_brief` (SDK `Client::inspect().site_brief`, CLI `clast-browser site-brief TAB`)
summarizes the current HTTP or HTTPS origin of a tab opened by this session.
Use `clast-browser site-brief TAB --json brief.json` to print the same summary
and save its structured evidence to a file. Both forms show the origin with
the same credential redaction as cross-origin destinations.

- Paths keep route words and replace IDs with `{id}` when their shape,
  observed values or repeated requests provide evidence. A word-like slug
  seen once with no other evidence can remain. Query parameters appear by
  name. JSON and form bodies contribute field paths and types, and
  `{key}` marks withheld names. The brief checks a JSON object's full key set
  for copies of observed response strings, including strings from arrays.
  The brief masks the keys when they all match observed response strings,
  or when the object's values share a type and at least two keys match.
  Repeated fetches use the same rule. GraphQL operations and batches have
  brief-local numbers. A single operation shows its name when safe.
  Persisted query hashes and document IDs stay private.
- Traffic endpoints include documents, Fetch, XHR, event streams, WebSocket
  handshakes and form posts. Cross-origin calls from the selected origin's
  pages show their destination origin. Same-site endpoints come first.
  Static assets and requests with unknown provenance count toward gaps.
- Script hints come from relative `fetch` strings and simple URL templates
  in current pages. They carry no observed method, status or body.
- Actions report the call kind and any safe caller-supplied ID. They list
  requests started before the next recorded action in that tab. Background
  requests can fall in the same interval.
- Structural document selectors from `inspect` and workflows carry current
  match counts, including zero. A workflow selector belongs to the origin
  where its step ran. Word-like test IDs can appear. Attribute values such as
  titles, link targets and input values are withheld.

The brief reads recent evidence from up to eight tabs opened by the asking
session. Requesting a brief for a tab used by another caller returns
`forbidden`. The brief excludes other tabs used by another caller. If
ownership changes during the read, the brief returns `busy` and the caller
can retry. Focusing a tab preserves its ownership.

Redaction uses retained traffic and page URL fragments across the session's
sites, typed passwords from its open tabs, and workflow secrets that the
asking caller supplied in any open tab. This includes tabs outside the
eight-tab sample. A mixed tab contributes password and fragment evidence from
before handover. Closing a tab or ending the browser releases that evidence.

The brief learns copies of credentials from retained traffic and page URL
parameters, including fragments that have since been removed. A recognized
credential name qualifies a value unless it is all lowercase ASCII letters and
shorter than eight bytes. JSON numbers under credential names qualify when they
have at least four digits. So do values in a list under such a name, and values
in an object there that look like credentials. A cookie with an ordinary name
also qualifies if its value has eight bytes or more and mixes letters and
digits, or mixes upper and lowercase letters and punctuation with at least
eight distinct bytes. Full URLs and paths starting with `/`, `./` or `../` are
ignored. Basic uses the password when present and the username when the
password is empty. Only secret Digest parameters qualify. Learned values under
eight bytes match whole tokens. Longer values also match inside names if they
fit in the rendered text. Workflow secrets and typed passwords use their usual
stricter matching.

The brief sends no requests to the site and leaves frozen or unloaded tabs
asleep. Gaps count missing and omitted evidence, including expired recordings,
unavailable documents and bodies skipped by the shared 3 MiB parsing limit.
The service caps the brief at 96 endpoint requests, 48 endpoints and 64 fields
per schema.
Page titles, body values, headers and script source stay outside the brief.
When the text reaches its limit, it counts the pages and endpoints left out.
Treat both forms as untrusted page evidence.
Available in Chromium and hosted WebKit. A WebKit brief records request
shapes and action-linked traffic. It lists missing response bodies, scripts
and unavailable selector counts under gaps. WebSocket traffic is absent.
Other engines answer `unsupported` when they lack traffic recording.

## Credentials in replies

`network`, `network_messages`, `request`, `response_body` and `scripts` never show
the credentials they recognise, and no option turns that off. Names stay, values
read `[redacted]`:

- `Authorization`, `Cookie`, `Set-Cookie` and proxy credentials, and every
  header, query parameter, form field and JSON, JavaScript or GraphQL member
  whose name says it is a credential, such as `access_token`, `apiKey`,
  `client_secret`, `password`, `session` or `sig`. Under such a name, every
  value in an object or list is hidden. JSON inside a string, a URL inside a
  parameter, and text with JSON, percent or HTML quote escapes are covered too,
  also inside each other, up to a fixed amount of decoding.
- The login in `https://user:password@host`, and an OAuth `code`.
- JSON Web Tokens, what follows `Bearer` and `Basic`, and tokens with a known
  prefix (GitHub, GitLab, Slack, Stripe, AWS, Google, npm and others), under any
  name.

Values the service knows read `[secret]`: workflow secrets, and on Chromium and
hosted WebKit what the tab's password fields held (the last 256 values, half of
them kept for typed ones), also URL- or JSON-encoded. On WebKit, and in a personal
Chromium tab that it shares, the Mac app hides the latter itself: they never reach
the service. While one was being typed, it is hidden from its fourth character on.
A password of 1 to 3 characters
is hidden only where it is a whole string or parameter. In a session's own
Chromium, a copy in the host of a URL is hidden too, in lowercase and with letters
outside ASCII encoded (`xn--…`), as browsers write hosts. Such a password has to be
one or more whole labels of the host.
`network`'s filters match what is shown, and `search` skips a match that touches a
hidden value, so neither can be used to guess one. Sizes and positions stay those
of the original, so they can tell how long a hidden value is.

It cannot recognise:

- a credential with no known shape under a name that does not say so, in a URL
  path, or in a `{"name": ..., "value": ...}` pair;
- one in a hidden form field or another HTML attribute, or in text that does not
  quote it, such as YAML;
- anything in a binary body, or that the page encrypted, hashed or
  base64-encoded;
- one that is split over several messages;
- a password in a closed shadow root;
- one in an open shadow root that a script attaches to an element that was already
  in the page, until the page has loaded or, after that, gets input;
- one in a shadow root that is gone again while the page is still being read;
- one that a script puts in a field and takes out again at once;
- one that a script puts in a field that was already there, until the page adds or
  removes a node, changes a text or an input's `type` or `value` attribute, or gets
  input. In a page with more than 64 password fields it can take 50 ms longer.

It also hides some harmless values, such as a paging token.

## Performance traces

Run `clast-browser trace TAB start`, act on the tab, then run
`clast-browser trace TAB stop`. The stop prints the same summary and path as
the MCP tool `chromium_trace_stop`. Start and stop can run in separate processes.

`chromium.trace_start` and `chromium.trace_stop` (SDK, feature `recording`:
`recording().chromium_trace_start`, `chromium_trace_stop`) trace one tab
around whatever the client does in between. Other engines answer
`unsupported`. Chromium runs one trace per browser process. A second start
in the same process, including from another workspace sharing it, answers
`busy` until the first trace stops or its tab closes. Workspaces with their
own processes can trace at the same time. The stop returns a summary: load timings from
the main frame's last navigation, main-thread tasks over 50 ms named by the
function or work that took most of each, and the five largest kinds of
main-thread work. The raw trace goes to `<state-dir>/traces/` (mode 0600; each
workspace's newest 16 are kept), and the reply names the file. It keeps only
the renderer processes of the tab's frames: Chromium also records the browser
and GPU processes, which can carry other workspaces' URLs. A renderer the tab
shares with a same-site tab of its own workspace is kept whole. A raw trace
over 128 MiB fails; trace a shorter action. A stop can take about 5 s longer
when a page process started during the trace, as after a load of another site
or of a page that crashed: Chromium waits that long for a process that never
confirms the end. The stop still returns the captured trace. When Chromium
took 5 s or more to end it, the summary says how long (`slow_end_ms`); a very
large trace can take that long too. The summary hides a password that a page
copied into an address, also in another tab of the workspace. The raw trace has
the addresses as they are.

A page process that starts during the trace joins it on its own, sometimes only
after its page has loaded. The stop therefore lets the trace go on for 0.1 s
when a page loaded during it. If a process still had not joined, as on a busy
machine, the summary says so (`incomplete`): the events of that page or frame
are missing. `load` is empty when they are the main frame's. It is also empty when
the trace ended while the next page was still arriving in a process of its own:
it never shows the page before. Trace again and stop a little later.

## Recordings

Run `clast-browser record TAB start`, act on the tab, then run
`clast-browser record TAB stop`. The stop prints the file path, duration and
frame count. MCP has `chromium_record_start` and `chromium_record_stop`.

`chromium.record_start` and `chromium.record_stop` (SDK, feature `recording`:
`recording().chromium_record_start`, `chromium_record_stop`) record one tab
as a video around whatever the client does in between. Other engines answer
`unsupported`. Each tab records once at a time; a second start on the same
tab answers `busy`, while other tabs and workspaces record at the same time. The video is a QuickTime movie (`.mov`) of
the JPEG frames Chromium's screencast sends, each shown until the page next
painted, so a still page adds nothing and the movie lasts from the start to the
stop. QuickTime Player, VLC, mpv and ffmpeg play it; browsers do not play JPEG
video. Frames are scaled to fit 1920 px. The movie goes to
`<state-dir>/recordings/` (mode 0600; each workspace's newest 8 are kept), and
the stop names the file with its duration and frame count. A movie that reaches
256 MiB ends there and the stop says `truncated`. Closing the tab discards its
recording, and a tab that is recording is never unloaded while idle.

## Comparing screenshots

Use `clast-browser screenshot TAB FILE --full-page` to capture a whole page.
Omit the flag for the viewport, or use `--ref REF` for one element. On
Chromium and hosted WebKit, a screenshot of an element does not scroll the page.
If a scrolling part of the page cuts the element off, that part moves for the
capture and then back. On WebKit the person can see that for a moment, and with
a WebKit older than Safari 26 a part in a closed shadow root does not move, so
the picture lacks what it cuts off. An element larger than the part shows only
as far as the part does. Content that loads or appears only once it is scrolled
into view can be missing: scroll the element into view first with `pointer`'s
`scroll_into_view`. A bar fixed over the element shows in the picture. Use
`clast-browser compare-screenshots BEFORE AFTER [--diff FILE]` to compare two
local PNGs without connecting to the service. It prints width and height,
changed and total pixel counts, the proportion changed, and the smallest
rectangle covering the change as `x y width height` from the top left.
Completed comparisons exit 0. Comparison errors exit 1.

The images must be the same size. Comparison uses exact 8-bit RGBA values.
Each file can be up to 512 MiB, 65,536 pixels per side and 536,870,912 pixels
in total. It accepts still, noninterlaced PNGs. When pixels change, `--diff`
writes a private PNG at a new path. It shows changed pixels in pink and the
rest in light gray. On Windows, `--diff` requires a folder other accounts
cannot open.

In MCP, `screenshot` with `save: true` returns the path and size instead of
sending the image. Pass those paths to `compare_screenshots` as `before` and
`after`. The tool returns the counts and saves a difference PNG when pixels
change. It also sends that PNG inline if it is at most 256 KiB and 4,000,000
pixels. All workspaces on the same state directory share the private
`<state-dir>/captures/` directory. It keeps the newest 64 screenshots and,
separately, the newest 16 differences.

## Events

`subscribe` (SDK: `Client::subscribe`, which consumes the connection) turns a
connection into its workspace's event stream; keep another connection for
requests. Events come in order, from the subscribe on:

- `tab_opened` comes first for each tab, before its first page loads. The
  tab can be listed, used and closed from then on. An open whose page fails
  to load closes it again (`tab_closed`). A tab a page opened (a
  `target="_blank"` link or `window.open`) comes this way too. In Chromium
  its first page's navigation events follow `tab_opened`, and a page that
  opens a dialog at once is a listed tab whose dialog can be answered; other
  engines may still miss a first page's navigation events. `list_tabs` names
  the tab that opened it in `opener`. In Firefox, `opener` is missing for a
  Shift+click on a link that the page may not open itself: one in a closed
  shadow root or in a sandbox without `allow-popups`. In Chromium `list_tabs`
  also says `opened_behind` for a tab that belongs behind the shown one: Ctrl or
  ⌘ was held, or the middle button was used, and Shift was not held. In Chromium
  and WebKit a page opens a tab only from a click or key press, one per input;
  others are closed unlisted (Chromium) or never open (WebKit). In Chromium that
  includes the tab a link
  opens for a click with Ctrl, Shift or ⌘ held or with the middle button. A click
in a Firefox tab opens one tab at most too, also when a script makes more clicks
of it.
- `popup_refused`: the page in this tab tried to open a tab that was refused
  (no click or key press allowed it, the input already opened one, or there
  was no room). Chromium and WebKit send it; Firefox does not yet. In WebKit it
  comes for `window.open` and for a second window of one input, but not for a
  link or form that a script follows without a click. There, a tab sends at most
  five a second, and the Mac app and the service must both be new enough to
  know the event.
- `file_activity`: a download or picker was refused or timed out, or an
  approved download finished or failed. See [Downloads and file pickers](#downloads-and-file-pickers).
- `tab_closed`.
- `navigation_started`, then `navigation_committed` (a new document: refs from
  before are stale), or `navigation_failed` when it ended unfinished. Either
  no document came (an HTTP 204, a download: the tab keeps its document),
  or its load stopped before the load event (the tab shows what loaded).
- `url_changed`: the same document, through the history API or a fragment.
- `title_changed`: the document's own title (page text, cut at 8 KiB). It can
  be empty, where `tab_info` shows the URL instead.
- `load_state`: `loading` from each commit, then `interactive` and
  `complete`, which ends the navigation. A move within the document has no
  load state.
- `notice`, for each notice a response of the workspace carried on any
  connection. It can come just before or after the events of the call that
  caused it.
- `picked` and `pick_cancelled`: the result of a pick, see below.
- `note_anchor_lost`: an element the tab's note markers point at left the
  document without a navigation. In Chromium it also comes while a note is
  `missing`, as its element may be back: once when the first one is, and then
  when the page or a frame in it changed or loaded something, at most once a
  second. An element in a new shadow tree of an element that was there before
  is noticed when it gives that one another size, or with the next change.
  Call `set_note_markers` again to learn which notes are missing now. Firefox
  has no markers and sends none.
- `browser_exited`: the browser exited while idle, or crashed (`crashed`).
  Every tab is gone, and no tab event of that browser follows; a notice of
  a call that was already running may still come. An idle exit is
  announced when it happens. A crash is announced once, as soon as a call
  in flight at the crash, the next call or the idle check notices it.
- `note_changed`: a note was sent or changed status (see [Notes](#notes)),
  with its `tab`. Creating a draft sends nothing.
- `note_group_changed`: linking or unlinking changed the groups the subscriber
  can read on `tab`. Changes in access alone send no group event. Read the
  notes before answering.
- `shares_changed`, to the person's clients only: an agent came to a shared tab or
  lost it (see [An agent in a shared tab](#an-agent-in-a-shared-tab)).

Events never cross workspaces. Tab ids are the ones the client uses (`t1@1`
after a restart), and the stream outlasts restarts and crashes.

Beyond what the socket buffers, the stream keeps up to 256 events a subscriber
has not read. A subscriber that falls further behind gets `lagged` with the
number it missed, then the newest events. If the service itself falls behind
the browser, the subscriber gets `lagged` without a count. Either way it
should list its tabs again. A slow subscriber never holds up the service or
other clients. The stream ends when the client sends anything or hangs up.
A tab that closes itself (`window.close`) sends no `tab_closed`; the next
`list_tabs` drops it.

## Element picker

`pick_start` (SDK: `Client::pick_start`) lets a person point at an element in
a tab. The page shows a hover highlight, which an agent's screenshots and the
captures of notes leave out on Chromium; a click picks the element under the
pointer and Escape cancels. A disabled control is picked like any element, and
a click in a frame picks the frame. The call returns
at once, and the result is one event on the `subscribe` stream:

- `picked`: `ref`, `bounds` (the element's border box in viewport CSS pixels
  at the click) and `revision`, with `extend` if Shift was held and `in_row`
  if something sits beside the element. The ref is in the series snapshots use, so
  `click` accepts it and a snapshot that names the element gives it the same
  ref. It goes stale with the page's revision like any ref.
- `pick_cancelled`: Escape, `pick_cancel` (a no-op when no pick runs), a
  navigation, an element that could not be named, or a hosted WebKit view
  sleeping or losing its host.

`pick_cancel` also ends a pick while the page has a dialog open. The overlay
then goes with the dialog, before any later input.

One pick per tab: another start answers `busy`. The overlay is one
engine-neutral script (`crates/engine/src/picker.js`) in a closed shadow root,
removed with all its listeners when the pick ends: nothing stays in the page's
DOM or console. Only real input counts, not events a page script dispatches.
The engine keeps a person's mouse buttons from the page while a pick runs: no
page, and no page in a frame, hears of a press, a release or a click. Pointer
moves and keys still reach the page, so a menu that opens on hover stays open.
Enter on a focused button of the top document picks it, but a listener the page
added on `window` before the pick started sees that click first, and in a
focused frame the key presses the button.
Chromium uses an isolated world with a CDP binding. The macOS WebKit engine
loads the same script through `WKUserScript` and registers its message
handler in the isolated client world. Firefox runs it in the engine's BiDi
sandbox and reports through a BiDi channel. Only the engine can access these
bindings. WebKit and Firefox see the host of a closed shadow root when a
click comes from inside it. The MCP server and CLI have no event stream, so they do not
expose the picker.

With the `anchor_lookup` capability, `picked_anchor {tab, ref}` (SDK
`client.anchors().picked`, feature `anchors`) saves an opaque anchor for a ref from the picker at
the current revision. A ref without an anchor answers `unknown_ref`. The
anchor includes the page URL and may contain untrusted page text. Keep it
opaque when storing or passing it on. A password that the page copied reads
`[secret]` in the page text, on Chromium and WebKit, and on Chromium also in the
URL, by the rules for tab info. In the page text the start of one does too, from 4 characters on, as the
text can be cut off. The anchor still finds its element, with these limits:

- With a hidden URL, until the service restarts. Then it answers `other_page`.
- With hidden page text, in the workspace that saved it, for the last 256 such
  anchors, until the service restarts. On WebKit the Mac app keeps them, for all
  its workspaces together, until it quits. Otherwise it answers `missing`, or
  `other_page` when the URL does not match either.

`lookup_anchor {tab, anchor}` (SDK `client.anchors().lookup`) returns one of
four statuses.

- `found {ref, revision}` when exactly one element matches the saved tag,
  text, identity attributes, context and scope, and exactly one matched
  when picked. Use the ref at the returned revision.
- `ambiguous` when several elements match now, or when several matched at
  pick time and one remains, or when the match has no text or identity
  attributes. DOM position cannot settle a tie.
- `missing` when the current document has no match, or the workspace no longer
  knows the anchor's hidden text.
- `other_page {url}` with the tab's current URL if it differs from the saved
  URL after ignoring fragments.

A replacement element with the same recorded identity can take over an
anchor. An unreadable page answers `engine`, and an invalid anchor answers
`bad_request`. If the page changes during lookup, retry on `stale_revision`.

## Feature overlays

Feature and app grants can call `set_overlay {tab, revision, items}` and
`clear_overlay {tab}` in their workspace. The SDK exposes them as
`client.overlay().set` and `client.overlay().clear` with the `overlay`
feature. Chromium, WebKit and app hosts that declare `overlay` support these
calls. Firefox and older hosts answer `unsupported`. Other roles receive
`forbidden`.

Each set takes up to 200 items. Larger sets answer `bad_request`. Each item
takes a `ref` from the supplied tab revision, an optional `badge`
string capped at 32 characters, and an `outline` flag. The reply lists refs
under `drawn`, `hidden` (connected, with no mark in the viewport), and
`missing` (no live element). A stale tab revision answers `stale_revision`.
A badge sits above its element, or below one at the top of the viewport, or
inside one that fills it. The
badges of a layer go side by side, 2 pixels apart, and overlap only when the
viewport has no room left for that.

Setting items replaces only that grant's layer on the tab. An empty set
or `clear_overlay` removes it. Connections sharing a grant share its layer.
The layer ends when the last connection closes or the grant is revoked.
Navigation to a new document clears the drawing. To redraw after load,
look up saved anchors and use their new refs and revision.

[`examples/bug-reporter`](../examples/bug-reporter/src/main.rs) does this from
outside the workspace. The person clicks an element, it keeps a badge there
across reloads, and an agent reads the bug from the example's own MCP server.

## Record an element

On Mac, pick an element in WebKit and choose **Record element**. When watching
Chromium in the window on Mac, Linux or Windows, hand back control first, then
choose **Pick element to record**, the camera in the toolbar. Click the element
to start: the click takes control of the tab and does not reach the page. You
can hand back and take control again during recording. The bar shows the elapsed
time and a **Stop** button. Watched Firefox tabs do not offer it.

The clip follows the element as it moves or changes size. Keep it fully
visible. When it leaves the page view, recording pauses and the last picture
holds until the element returns. In watched Chromium, sampling also pauses
while you drag, to keep the page's pointer events working. The rectangle includes anything drawn over
the element. Check for private content before sharing. A single marker shows
page input from either the person or the agent, with a ring for clicks.
The recorder does not read the desktop pointer or record audio.

Choose **Stop**, then **Play**, **Save…** or **Discard**. Until you save, the
clip lives in memory and closes with the window. On Linux and Windows, leaving
the session waits until you save or discard it; another tab of the session keeps
it in the bar. Save to a new
file. On Linux, **Save…** needs a desktop portal with a file chooser. Use
`.mov` for a QuickTime movie with lossless PNG frames (play it with VLC or
ffplay), or `.png` for an animated PNG you can open in a browser. The new
file is readable and writable only by your account; on Windows it takes the
access of the folder you choose.

The recorder samples up to six times a second for one minute or 32 MiB of
compressed frames. Each crop can span up to 2,048 pixels per side and
2,073,600 pixels in total. Navigation, closing the tab, losing the element
or a capture timeout ends the clip. You can save the frames already captured.
If there are none, the bar closes and the window says why. See the [engine limits](recording.md#engine-limits).

## Takeover

In the window on Linux and Windows, Ctrl+Alt+H takes the watched tab and gives
it back. The page never gets these keys.

A person takes a tab from the agents with `takeover` (SDK: `Browser::take_over`)
and gives it back with `hand_back`. Only a connection with the workspace's
host token may take a tab; an agent token or grant gets `forbidden`, so an
agent never marks a tab as under human control. The lease belongs to the
connection that took it. While it lasts:

- Other connections' `navigate`, `back`, `forward`, `reload`, `stop`, `click`,
  `type` and `close_tab` on the tab answer `under_human_control`. A workflow
  checks before each step and while a step waits, and stops at that step with
  the same error, also when the takeover already ended. One that waited behind
  another call during the takeover stops at step 1. A call already
  running when the tab is taken finishes, and the hand-back waits for it;
  only a drag ([Pointer](#pointer), `interrupted`) and a page script
  (`under_human_control`) stop early. A page load,
  `stop`, `close_tab` or input that still waits, as behind another call in the
  tab or for the person's answer to a login fill, has not started and gets
  `under_human_control`, also when the person handed the tab back before it
  could start. One that the service already sent to the Mac app for a WebKit
  tab still runs. The message of such a refusal says whether to wait for
  `handed_back` or that the person has already handed the tab back.
  A leased tab whose browser exited answers `unknown_tab` like any other.
- Reads (snapshot, screenshot, tab info, console, network) still work.
- The event stream says `taken_over`, then `handed_back` when the holder hands
  the tab back, closes the connection (`disconnected`) or closes the tab
  (`tab_closed` only).

Refs issued before the hand-back are stale (`stale_ref`), because the person
may have changed the page; take a new snapshot. An engine without the
`Takeover` capability answers `unsupported`.

### Driving a watched tab

The owner connection drives a headless tab of any session from its
[watch](#watching-a-tab) with `drive` (SDK: `Browser::drive`, on a connection
from `Endpoint::driver`) and hands it back with `drive_end`. Each `drive`
sends one input at viewport CSS pixels: `click` at `x`, `y` (`count` 2 for
the second click of a double-click), `wheel` at `x`, `y` by `delta_x`,
`delta_y`, `down` at `x`, `y` (`count` 2 for a double-click's second press),
`move` at `x`, `y` and `up` at `x`, `y` (`count` as `down`'s), `scale`,
`text` (plain text where the page's focus is; it commits a
composition), `key`, `compose`, `paste`, `copy`, `choose`, `color`, `back`,
`forward`, `navigate` to a `url`, `reload` or `stop`. A `down` leaves the left
button pressed until `up`, and `move` with `pressed` drags it, so a press,
moves and a release reach the page as one gesture: sliders, selections, HTML5
drag and drop. The service releases a button still down when the tab is handed
back or the driving connection closes. A `move` without `pressed` is a hover
(`:hover`, `mouseenter`) and answers `cursor` with the CSS cursor under the
pointer (SDK: `Browser::drive_hover`): `pointer` over a link, `text` over a field
or text, `default`, or the page's own keyword. `scale` (1 to 4) is the pixels
per CSS pixel of the person's display: until the hand-back the page's
`devicePixelRatio` and the frames follow it while its CSS viewport does not;
the shell sends it after its first gesture, so that gesture lands on the
layout of the frame it was aimed at. `move`, `up`, `wheel` and `scale` only
continue a drive: from a connection that does not drive the tab (evicted by
another driver, handed back) they are refused and never take it; a `down`, a
`click` or a key takes it. An optional `press` beside `input` (SDK:
`Browser::drive_press`) says how a press differs from a plain left one: `mod`
(⌘ on macOS, Ctrl elsewhere) and `shift` for the keys held with a `down`, an
`up` or a `click`, and `middle` for a `click` of the middle button. The page's
mouse events carry the keys; no key goes down in the page, so none stays down
after a hand back. Chromium and Firefox tabs of the service take it (the
`drive_press` capability). Other tabs, and a service older than the field, press
plainly, and `middle` is refused there or would be a left click: send it only
when `watched_dialog` answers `middle_click`. In Firefox on Linux the middle
button in a text field also pastes what was last selected in that session's
tabs, as Firefox does there. With a `text` of one character, `key` says that one
key typed it without an input method, with `shift` if that was held: a Chromium
page gets that key press instead of inserted text, so its `keydown` handler can
take it, and it changes no field that has no focus. A key's `code` and `keyCode`
are those of a US keyboard, or empty and 0 for a character it lacks. Firefox gets
all text as key presses. `back` and `forward`, the history buttons of a
mouse, take it too and do not wait for the page; with no history that way they
are refused with `navigation_failed` and take nothing. `navigate` and `reload`
take the tab and do not wait for the page either. `navigate` opens only `http`
and `https` addresses and `about:blank`, and waits up to a second, so that a
load that fails at once (an unknown host, say) answers `navigation_failed`;
an address that answers no page (a 204, a download) leaves the page as it was
and is no failure. `stop` stops the loading; like `move` it only continues a
drive. Until a server answers, Chromium holds back input to the page before.
`watched_dialog` answers `opening` during that time: send the page no input
then. Input that comes anyway, also from a page that starts a load itself
before `opening` shows it, is dropped and does not wait, so a hand back is
never held up; a release is still sent. `watched_dialog` also answers
`loading` until the page has finished loading, as a browser shows its stop
button. Chromium's screencast stays at CSS size, so at a
scale above 1 each frame is a screenshot, at most about 15 to 25 a second at
2×, and a viewport over 1920 CSS px at 2× is scaled down to fit 3840 px. While
the button is down the stream sends the screencast's 1× frames instead,
because a screenshot taken during an HTML5 drag left the page's pointer events
dead after the drop; the view is blurrier during a drag and sharp again after
the release. When the tab is handed back, or the driving connection closes,
the service moves a button still down out of the viewport and releases it (so
the page sees neither a click nor a drop) and restores the tab's density. What
the page refuses meanwhile (behind a dialog) stays owed and is done before any
other input reaches that tab. A `key` is `Enter`, `Space`,
`Backspace`, `Delete`, `Tab`, `ArrowUp`, `ArrowDown`, `ArrowLeft`,
`ArrowRight`, `Home`, `End`, `PageUp` or `PageDown`, optionally after `Mod+`, `Alt+` and `Shift+`, or `Mod+` with a
capital letter for a page shortcut (`Mod+A`, `Mod+Shift+Z`); `Mod` is ⌘ on
macOS and Ctrl elsewhere. `compose` shows its `text` at the focus as text
being composed, as a dead key or an input method does, replacing the last
composition (empty text cancels it); an optional `selection`, `[start, end]`
in UTF-16 units of `text`, is the input method's active segment, else the
caret is at the end. In a Chromium page `text`, `compose` and `paste` insert
nothing unless a text field, an editable element or a plugin has the focus.
Without one, a single character of `text` other than a space is a key press,
which a focused menu, for one, can act on. `paste` pastes `text` from the
person's clipboard with a `paste` event the page may cancel. `copy` sends the
focused element a cancelable `copy` (with `cut`, `cut`) event; a page that cancels it
answers with the `text/plain` it set and nothing is deleted. One limit: a
handler that opens a dialog blocks the page before its text can be read, so
that copy fails with `dialog_open` and copies nothing, even if the handler
already deleted its selection. Otherwise `copy`
answers `copied` with the page's selected text (the focused field's
selection, else the document's; a password field copies nothing), and with
`cut` deletes a selection in an editable field. Clipboard shortcuts are never a `key`: the
client reads and writes its own clipboard (SDK: `Browser::drive_copy`).

Chromium draws a `<select>`'s menu in no frame, and a date or color picker in
no screencast frame. A client that shows these popups itself sends `drive`
with `popups: true` (SDK: `Browser::drive_popups`); then the popups of its
input stay closed. Without the flag, and for agents' input, they open in the
page as before, and a service older than the flag ignores it.

With the flag, a `down` on a `<select>`, or an `ArrowUp` or `ArrowDown` key
on a focused one (also `Enter` where Chromium does not run on macOS, since
it opens the menu there), answers `popup` with an `id`, the options a person can see
(index, label, value, disabled, `<optgroup>` label; hidden options are left
out), the index it shows and its box. The `click` or `up` on a color input
answers `popup` with an `id` and its `#rrggbb` value. The client shows its
own control, then sends `choose` with the popup's `id` and an option's index,
or `color` with the `id` and a `#rrggbb` value. The page gets the value with
`input` and `change` events, as from a person's pick (untrusted events, as
`select` sends for agents). A menu chooses once; a color picker takes colors
until the next press. Like `move`, `choose` and `color` only continue a
drive. They are `not_interactable` unless the popup is the one this drive's
last press opened (a later press, a hand back or another driver closes it)
and, for a menu, the option still has the label and value it showed and is
enabled.

A listbox (`multiple`, or `size` over 1), a customizable select and a select
whose page prevents the press's default (its own dropdown, with its handler
on the select or delegated to an ancestor) are left to the page. Date, time,
month and week fields keep their picker closed and take `text` digit by digit
as key presses, since they ignore inserted text.

Not covered: selects and date fields inside iframes, whose popups open in the
page out of sight; a page that stops the press's propagation before it
reaches the window, which keeps Chromium's popup; and a picker opened by the
page's own `showPicker()`.

The Mac shell opts in. It shows a select's menu as a native menu over it,
once the button is up, and a color input's picker as the system color panel.
Both close on the next press, the hand-back or a failed drive, and a pick
from either reaches only the popup it was shown for.

The first input takes the tab over for the connection as `takeover` does,
with the same lease, events and refusals: the agent's call in flight
finishes, a drag stops, then the input reaches the page once. Malformed
input is `bad_request` before anything is taken. In the Mac shell only a press
or a key takes the tab: a scroll, a hover or the end of a gesture never does,
and queued moves and wheel deltas are folded into one so a drag or a trackpad
fling does not lag behind the hand.

One tab on the machine is driven at a time: a drive of another tab, from
any connection or session, hands the earlier one back first. An earlier tab
whose page hangs does not hold up the new one: its agents get it back once the
person's last input to it is over. The new tab waits for that at most 250 ms, so
`handed_back` for the earlier one can come after `taken_over` for the new one. An input
that still waits to take its tab when the person takes another ends with
`interrupted`. While driven,
a watch of the tab sends Chromium's frame stream at `view.drive_fps`; after
the hand-back it returns to `view.watch_fps`. Firefox has no such stream: its
tab is captured at `view.drive_fps` while it changes, and up to twelve times
less often while it stays the same. A tab that is being recorded
keeps the watch rate, and a recording does not start while a person drives
its tab (`busy`). Closing the driving connection hands the tab back
(`handed_back`, `disconnected`). Chromium on Linux, and on a Mac when
chosen, drives, and so does [Firefox on Linux](firefox.md#a-person-at-the-tab);
hosted WebKit answers `unsupported`.

## Notes

A person pins a note on an element, an agent fixes it and answers with a
capture, and the person resolves it. The SDK has every step; the MCP server
gives agents `notes`, `note_ack`, `note_answer` and `note_image`.

In the window on Mac, Linux or Windows, **Annotate** in the toolbar picks an
element in a watched Chromium tab, and **Show notes** opens the panel to send,
read, answer and resolve notes. In an agent's WebKit tab, which only the Mac
app shows, **Annotate** is off and its tooltip says so. On Linux and Windows, going back to the session
list or to another tab waits until you add, send or cancel what you are
writing; closing the window drops it.

Tab and Shift+Tab go through the panel, also out of the field you write in, and
the list scrolls along. Escape closes an edit or a reply without new words. With
new words it closes nothing and says how to save or cancel them.

While writing a note, Shift-click adds or removes elements. The page numbers
the selection in order and the editor sits by the last element. A plain click
moves that last target and keeps the others. **Undo** restores the previous
selection, as does ⌘Z (Ctrl+Z on Linux and Windows) after undoing the text.

When the page has the keyboard, walking starts at the hovered element, the
last pick still in the page, the focused element, or the first element in
the page, in that order. Up goes to the parent, Down to the first child,
and Left and Right to the adjacent siblings. Enter picks, and Shift+Enter
adds or removes the element. Press ⌥⌘P (Ctrl+Alt+P on Linux and Windows) to
switch between the editor and the page. A pick returns the keys to the editor.

**Add** saves one draft per selected element with the same text. If it stops
partway through, the editor keeps the remaining targets and locks the text.
**Add** again joins the remaining drafts to the same group, or starts a new
group if the first draft was sent or removed. Chromium and hosted WebKit draw
the numbered outlines. The Linux window offers no notes on a Firefox tab, but a
client that drives one can extend its pick with `extend` on a click and with
Shift+Enter. In Chromium and Firefox, separate
pointer press and release calls make a plain pick. A workspace that
does not report the `pick_extend` capability gets plain clicks and none of
these keys.

The Notes panel shows a group in one card. The coverage line counts open,
answered and resolved targets. Choose a note ID to see that member's request,
captures and history, and to scroll to its element. The mark of an open member
also shows when its element is missing. Resolve each member after reviewing its answer.
The shown member's original and returned pictures load first. Load earlier
answers from **Show history**.

When the editable members still have the same words, **Save for all** edits
each one at its own request revision. **Only n2**, for example, saves only
that member. If another member has different words, **Save for 2 of 3** leaves
it alone. If a member refuses the edit, the panel names it and keeps the
words in the editor.

1. `Client::notes().create_note(tab, ref, revision, text, screenshot)` (feature
   `unstable-notes`) pins a draft on
   an element from the snapshot or picker at the tab's current revision
   (`stale_ref` if the revision differs), optionally with a PNG of the element.
   Drafts stay private to the person until sent: for an agent, a draft's ID
   answers `unknown_note`, its picture included.
2. `send_notes` sends every draft: each becomes `open` and sends
   `note_changed`.
3. The person can edit a draft or an open note with `edit_note` until an
   agent picks it up. Save checks the `request_revision` from `list_notes`,
   independent of the page revision. A changed open note wakes the agent
   once. If pickup wins the race, the person can keep the unsent text as
   a separate private draft with `follow_up_note`. After the person sends
   it, agents see the source note as `linked_to`.
4. The agent reads the note and calls `acknowledge_note_at` with that
   request revision before acting. Listing or claiming a tab leaves the
   note open. If the revision changed, read it again before pickup.
   An older agent that reads without revision support locks the delivered
   text against edits. That agent must read it again on a new connection
   or after the person reopens it. On older services that omit `request_revision`,
   use `acknowledge_note` and `answer_note` and leave editing disabled.
5. After its fix shows in the tab, the agent calls `answer_note_at` with
   the same request revision.
   The service finds the element again in the tab's current snapshot by its
   path: its line without the ref (`- button "Save"`) under its ancestors'
   lines (the document's own line, its title, left out), and its place among
   the elements on that path. It keeps a PNG of it with the revision. When
   nothing is on the path, or a different number of elements is so the note's
   one cannot be told apart, the answer is flagged `element_missing` and the
   capture is the viewport. A fix that hot reloads the page keeps its
   revision; the capture still shows the page as it is now. If the picker
   found an element without a snapshot path, the service uses its pinned
   ref in the original revision, and after a navigation looks for it by its
   tag, text and place in the page.
   The element is looked for only on the note's page: its URL without the
   fragment or tracking parameters (`utm_*`, `gclid`, ...). On another page
   the answer fails with `wrong_page`, naming the note's URL, and captures
   nothing; navigate back, then answer. If the PNG would exceed the
   workspace's image budget, the answer text is saved with the screenshot
   marked unavailable.
6. On an answered or resolved note, the person can use
   `reply_note(note, request_revision, text)` to open a new round on the same
   note and move the previous request and answer into its history.
   `reopen_note` starts a new round with the same request text and keeps the
   last answer visible until the agent answers again. A note holds up to 64
   rounds.
7. A reply can be about an element as it is now, such as an open menu.
   `pick_for_note(note, tab, ref, revision)` takes a ref from the snapshot or
   picker of the note's tab and captures the element at once. Only the
   connection that made the pick can read, replace or send it. (Subscribers of the
   workspace still get the `picked` event, as for every pick.)
   `reply_note_on` sends it with the reply if it is on the note's page, else
   it fails with `wrong_page`. `follow_up_note_on` pins a new linked draft on
   its element, on any page. A reply without it, `discard_note_pick` or the
   end of that connection drops it. If the element is gone by then, the call fails, for one with
   `stale_ref`, and an earlier pick stays.
   The note keeps its first element, and its badge stays there. An answer to a
   reply with a pick shows the picked element. `reopen_note` repeats the
   request with its pick; the next reply starts without one.
8. One request can be about several elements of a page.
   `create_grouped_note(first, tab, ref, revision, text, screenshot)` pins a
   draft in one group with the draft `first`; each member has the first note's
   id as its `group`. It fails with `note_state` once `first` was sent and with
   `wrong_page` on another page. An older service ignores the group, and the
   note it answers has none. Every member is a note of its own: the agent takes
   it on, answers it and gets a reply at its own `request_revision`, and the
   person resolves it alone. Editing one gives only that one other words.
   `answer_note_once` answers like `answer_note_at`. A note that already has
   the same answer to that request keeps it if the element was found, even
   if the picture exceeded the storage limit. Repeating the call tries again
   for a failed capture or a viewport fallback. An older service captures again.
9. The person can link notes after sending them. `note_link` takes `notes`,
   a list of at least two distinct ids. Each named note must be open or
   acknowledged, and all must be on the same page of the same tab. If one
   fails, the reply names it and nothing changes. The notes join the one
   existing group they name, or start a group with the oldest note as its id.
   The reply contains the whole group. Repeating the same link leaves it as
   it is. Words, request revisions, acknowledgements and pictures stay with
   each note.
10. `note_unlink` takes `note` and removes it from its group at any status.
    The reply contains the former members with their current group ids, or
    the note alone if it already had no group. If the group's first member
    leaves, the oldest remaining member takes its place. A single remaining
    member has no group. Each note keeps its answers and history.

The host and app use SDK `link_notes(notes)` and `unlink_note(note)`. The owner
passes `session` with `link_notes_in(session, notes)` or
`unlink_note_in(session, note)`. Older services return their typed
unknown-operation error. Watchers get one `note_group_changed` with the tab
when the groups they can read change. A group change starts no agent turn.

The Notes panel shows one card per group. Its header counts the notes and
shows how many are answered (●), open (○), resolved (✓), or open with their
element missing (!).
It also counts answers without a picture. Each member's button opens its own
evidence and actions. The shown member has a blue border and semibold text.

On the current page, choose **Link…** on a sent note awaiting an answer.
Choose the other notes and select **Link 2 notes** (the number follows your
choices). An existing group counts as one choice, and you can extend one
group at a time. Use Tab and Space to choose with the keyboard. **Cancel**
or Escape leaves the notes as they were, and so does **Annotate**. In the
Linux and Windows window Escape does so wherever the keys are, unless you
control the page. A service refusal appears above
the list, where you can adjust your choices and try again.

The group opens on the member you started from. Page through the group to
see each member's request, answer and pictures. An edit offers **Save for all**
only when more than one editable member has the same words. Choose **Unlink**
on the shown member to remove it from the group at any status. When one
member remains, both notes appear separately. Only a note that waits for an
answer can be linked again.

MCP `notes` shows the current request and earlier rounds in chronological
order. Use the current `request_revision` to acknowledge or answer. All
rounds share the original pin capture (`note_image` with `image: "pinned"`).
A round about a picked element names it, and `image: "picked"` is its PNG.
With `image: "answer"` or `"picked"`, omit `round` for the latest one or pass
an earlier round number for its PNG. If a capture is unavailable, read the answer text
in `notes`. SDK callers can read earlier captures with `note_round_image` and
`note_pick_image`.

MCP `notes` shows a group as one entry with each member's status,
`request_revision`, and own words where they differ. Shared request and
answer text appears once. Earlier rounds are only counted there. `notes` with `note`
shows one note in full. `note_ack` and `note_answer` take `notes`, a list of
`{"note", "request_revision"}`, instead of `note`, and go through them one
after the other. One that is refused, such as a changed request or a failed
capture, does not stop the others: the reply names it and why, and is an error
only when all were refused. When the storage limit leaves a member without a
picture, the reply names it and says the answer text was saved.

With the `markers` capability, `Client::notes().set_note_markers(tab, note_ids)`
replaces the tab's badges. Pass an empty list to clear them. The reply lists
`drawn` for badges in view, `hidden` for connected anchors without a visible
badge, `missing` for notes without a resolved live anchor on their page, and
`elsewhere` for notes pinned on another page than the tab's current one. If the page
changes during placement, the service resolves the anchors once more before
returning `stale_revision` on a second race. Hosted WebKit draws the badges
in a native view and clears them on navigation. See
[view hosting](view-hosting.md) for geometry limits and compatibility.

Notes on the same live element share a badge such as `n1 +1`. The open note
comes first, and every member is listed in `drawn` or `hidden` and in a set
in `together`. A requested ID the agent cannot see, including a person's
private draft, is reported as `missing`. In the Notes panel, choose a note
under **Also on this element:** to open it. The badge leaves clicks to the page.

Chromium draws the badges in the page, on a [feature overlay](#feature-overlays)
layer of their own. A watch and Chromium recordings show them. Screenshots,
note captures included, leave them out: while one is taken, the badges can
blink in a recording or in the watch of a tab you control. A page script can see
that an overlay exists but not read it. A note inside a frame counts as
`hidden`. Firefox answers `unsupported`.

An agent can claim a tab's notes. `NoteClaims::open(client, holder)` turns a
connection into that agent's claims (`holder` names it to the person) and
returns `NoteClaims`: `claim(tab)`, `release(tab)` and `next()`. One
connection holds a tab at a time; another's claim or release answers `claimed`
with the holder's name. On the same connection, in order with the replies,
come `note_changed` and `note_group_changed` for its tabs only, `tab_closed`
when one closes, also with its browser (its claim ends), and `lagged`.
Changes in access alone send no group event. Read the notes before answering.
Claims also end with `release` and with the connection. It needs the `events`
capability.

The workspace's event stream says who holds a tab's notes: `notes_claimed`
with the tab and `holder` when a claim starts, and without `holder` when a
release or the connection ends it (a close or exit sends only its own event).
`list_tabs` gives each tab's `notes_claimed_by`. The shell shows a claimed tab
with a bot badge whose tooltip names the holder.

The MCP server's `claim` and `release` use one such connection, named by the
client and process (`claude-code (pid 4242)`), so a cancelled tool call never
ends a claim. Each `note_changed` becomes a `notifications/clast/note_changed`
notification with the note id, tab, status and request revision when available.
Each `note_group_changed` becomes a `notifications/clast/note_group_changed`
notification with the tab. Read `notes` again after it.
When the agent may have missed
some, it sends `notifications/clast/notes_missed` with the tabs and
`claims_lost`: after a lag (it claims its tabs again first, to tell which it
still holds), when more than 256 notifications wait unread, or when a closed
tab or the connection ended its claims. The agent then reads `notes`, and
claims again after a loss.

The server also declares the Claude Code channel capability
(`experimental["claude/channel"]`). When the person sends, edits, reopens or
replies to a note, the server sends `notifications/claude/channel` so Claude
Code starts a turn without chat input. It also sends that event after
`notes_missed` if a request or claim may have been lost. When only group
changes were dropped from the notification queue, it asks for a refresh.
The agent's own
acknowledgements and answers send none. The event includes ids, status and
the request revision when available. Read the text with `notes`. Other clients ignore it.
Custom channels are a development feature in Claude Code, enabled per
session:

```sh
claude --dangerously-load-development-channels server:<name>
```

`<name>` is the server's key in the MCP configuration. The flag needs a
claude.ai login or a Console key and is ignored with `-p`. Team and
Enterprise organizations must also set `channelsEnabled`.

### Waiting for notes in any harness

Where channels are not available (T3 Code threads, Codex, the Agent SDK,
scripts), `clast-browser notes watch` waits for notes instead:

```sh
clast-browser notes watch [--tab TAB] [--once] [--json]
```

It prints one line per open request revision, starting with the notes already
open. Sending, editing, reopening or replying gives the note a new request
revision.
The line is `note<TAB>ID<TAB>TAB<TAB>open<TAB>REVISION`. With `--json` it is
`{"event":"note_changed","note":"n1","tab":"t1","status":"open","request_revision":2}`.
Older services omit the revision in both formats. It
keeps running and reconnects by itself after a restart of the service or the
shell. On connection the list shows the latest open revision of each note.
It supersedes earlier events queued during that read. Since the watch cannot
recover intermediate edits made while disconnected, it then prints a
`notes_missed` line (also after a lag); read `notes` then. `--once` exits 0
after its first line. `--tab` watches one tab. Linking or
unlinking notes prints nothing.

It finds the agent's workspace the way the MCP server does:
`CLAST_BROWSER_TOKEN`, else the harness session's workspace, else a
join of the visible shell, as for the MCP server
(see [Joining by approval](#joining-by-approval)). It only reads the workspace's events, so the agent's `claim`
stays as it is. Without a token, a harness session or a shell it exits 1.

| Harness                      | Recipe                                                                                                                                               |
| ---------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------- |
| Claude Code with channels    | The channel event above; nothing to run.                                                                                                             |
| Claude Code without channels | Run `clast-browser notes watch` with the `Monitor` tool: each line is a notification.                                                                |
| T3 Code                      | Start `clast-browser notes watch --once` as a background command and wait for it with `t3_background_wait`. After handling the note, start it again. |
| Codex                        | Run `clast-browser notes watch --once` as a background exec; it wakes the agent when it exits. Start it again after each note.                       |
| A plain shell                | `clast-browser notes watch --once && <next step>`                                                                                                    |

`--once` re-armed after each note misses nothing: a note sent while it was
not running is still `open`, so the next run prints it at once. A note the
agent leaves unacknowledged therefore wakes it again.

A Claude Code `Stop` hook can keep the turn open while notes wait. The
watch prints open notes at once, so a one-second run tells whether any are
there. The turn then ends only once the agent has acknowledged every open
note. The hook finds the workspace by `CLAUDE_CODE_SESSION_ID` or
`CLAST_BROWSER_TOKEN`, else the CLI's kept grant for the visible shell:

```json
{
	"hooks": {
		"Stop": [
			{
				"hooks": [
					{
						"type": "command",
						"command": "timeout 1 clast-browser notes watch --once >/dev/null && echo '{\"decision\":\"block\",\"reason\":\"The person sent browser notes: read notes.\"}' || true"
					}
				]
			}
		]
	}
}
```

Notes belong to their workspace: another workspace's note id answers
`unknown_note`. They expire with the workspace's browser context, like
workflow evidence, because their tabs do. A workspace keeps at most 256
notes and 64 MiB of note PNGs (`note_limit`); a note's text is at most 4 KiB.
A step its status does not allow, such as answering a draft, is `note_state`.

## Hosted workspaces

An owner can create a workspace with `create_workspace{engine: "hosted"}`.
In the SDK, pass `WorkspaceOptions::new(WorkspaceEngine::Hosted)` to
`Client::create_workspace_on`. Its tabs live in an app that shows the page
views, not in the service's browser; the service stays the one authority for
tab ids, titles, URLs and page revisions. The app connects with the
workspace's host token as its host (`sdk::host::Host::connect`, a second connection
on the same socket, `host_hello`), receives each engine call as a `host_call`
(`open_tab`, `navigate`, `click`, `snapshot`, `pick_start`, ...), answers with
`host_reply` and reports the view with `host_event` (`committed`, `title`,
`view`, `picked`, ...). The app's own client uses the host token too; agents
use the workspace token or a grant. One host per workspace: a second gets
`host_taken`. `docs/view-hosting.md` has the design.

An app that shares a tab it already had, such as a personal Chromium tab
([when the service reaches it](chromium.md#when-the-service-reaches-a-personal-tab)),
uses `create_lent_workspace` with the owner token instead (SDK
`client.browser().create_lent_workspace()`). It answers like
`create_workspace`, with two differences: ending the workspace leaves its tabs
open, and it ends as soon as the app's host connection does, along with every
token and code for it.

### A workspace for the person's own tabs

An app that lets a person browse in Chromium tabs of their own makes a
workspace for them with `create_person_workspace` and the owner token (SDK
`client.browser().create_person_workspace()`, #1049). The window on Linux and
Windows does. It answers like `create_workspace`, with these differences:

- `token` is empty: no agent has one. The host token is for the app.
  `set_joinable`, `answer_join`, `share_tab` and `issue_grant` are `forbidden`.
- Its cookies and site storage stay in `<state-dir>/your-tabs/`, readable by
  you only, when it ends, its browser crashes or the service stops. The next
  such workspace has them. Open tabs, and cookies without an expiry date, go
  with the workspace.
- There is one at a time. A new one ends the last at once, also within its 10 s
  of `ending`. While a client is connected with the last one's host token, it
  answers `busy` instead.
- One browser at a time runs on the profile: it holds `your-tabs.lock`, also
  when its service was killed. The first call that needs a page waits up to 20 s
  for the last browser to go.
- It needs no place under the [limits](#limits-on-sessions-and-memory).
- `list_sessions` marks it `person` (#1137), because it is no agent's session.
  The window on Linux and Windows leaves it out of **Agent sessions** on this
  computer, whichever copy of the app made it. A service from before that does
  not mark it.

`start_load` with the host token (SDK `client.browser().start_load(..)`) sends a
tab to an address, as [`drive`](#driving-a-watched-tab) with `navigate` does, but takes
no tab: the app can send one on while the person drives another. It answers
within a few seconds, without waiting for the page, and the load goes on when
the connection closes. `under_human_control` means that the browser was not told
to go there. It works in every workspace whose engine takes drive input.

The workspace is Chromium only. A service from before it refuses it
(`unsupported` in the SDK). The owner token can make one, so keep that token
from agents you do not trust with these sign-ins.

### The profile host

The person's windows share one persistent WebKit data store, the profile, which
the service names: 32 hex digits kept in `profile-store` in the state directory,
the same after a restart. The app registers as the **profile host** with the
owner token (`attach_profile`, SDK `ProfileHost::attach`, which answers
`profile` with the store name) and keeps that connection open: the role lasts
as long as the connection, with or without a window, so the menu-bar-only app
holds it too. One profile host at a time: a second `attach_profile` answers
`host_taken`, and a workspace token answers `forbidden`. Agents' own WebKit
workspaces keep separate stores, and ending one never touches the profile's.
Only a "Clear browsing data" action removes data from the profile; Settings has
none yet, so nothing does. Persistent stores need macOS 14; before it the role
is not taken and each window keeps its own store.

### Another app as the visible browser

When an agent wants a window the person can see (`open_browser`), or a new
WebKit workspace needs a host, the service asks Clast Browser, which it finds
beside its own program. The person can put another app in that place:

```sh
clast-browser app set --socket ~/.my-app/requests.sock /opt/my-app/my-app --quiet
clast-browser app show     # the program, its arguments and its socket
clast-browser app reset    # Clast Browser again
```

An app can offer the same as a button: `set_browser_app{app}` and
`get_browser_app` (SDK: `client.browser().set_app(..)` and `app()`, feature
`browser`). They need the owner token; any other connection gets `forbidden`,
and an unattended run cannot use the command. The program and the socket are
absolute paths, and the program must exist, else `bad_request`. Name the program
file of a macOS app, in `Contents/MacOS`. The choice is kept in
`browser-app.json` in the state directory.

The socket says which app it is. Give each app one of its own. An app that
moved registers again with the same socket and its new path, and keeps its
workspaces and site data.

The service connects to the socket, sends one line and reads one:

| Request | The app | Answer |
| --- | --- | --- |
| `open` | Shows a window with a workspace an agent can ask to join, without taking the focus | `ok` |
| `host TOKEN [STORE]` | Connects as the host of this WebKit workspace within 60 s, out of sight, with its site data in `STORE` | `ok` |
| `forget STORE` | Deletes that site data | `gone` once it is deleted, `kept` if it could not be |

Any other answer refuses the request, and the service does not ask again. When
nothing answers `open` or `host`, it starts the program with its arguments, sets
`CLAST_BROWSER_SOCKET` and `CLAST_BROWSER_STATE_DIR`, and sends the line again for
up to 20 s. It never starts an app for `forget`: a store that no app removed, or
that it `kept`, comes up again when the app next takes a WebKit workspace. The
app outlives the service, so it should connect again when the service comes
back.
The SDK's `host::AppListener` does the listening;
[the embedding guide](embedding.md#be-the-visible-browser) has the steps.

On Linux and Windows a registered app gets only `open`: WebKit workspaces need
macOS.

Site data stays in the app that stored it. A workspace, or a project's own
space, therefore stays with the app that hosted it first, also after another one
is registered or the choice is reset. Only that app is asked to host it again or
to delete its data. If that app is gone, end the workspace, or delete the space,
to start again in the new one.

If the app does not run and its program is missing, `open_browser` and new WebKit
workspaces fail with its path and the two commands that fix it. The service does
not fall back to Clast Browser on its own.

#### Site sign-in for a headless workspace

A headless workspace starts signed out, and so does a [project's own
space](#a-projects-own-space). An agent asks for the person's sign-in
to one site with `request_site_signin{site, project?}` (SDK:
`Client::signin().request_site_signin`, feature `signin`, MCP tool `request_site_signin{site}`, CLI
`clast-browser request-site-signin SITE`), where `site` is a registrable
domain such as `example.com`. MCP and the CLI report their working directory
as the project, print the scope and the copied and refused counts, and add
what to do next to `host_unavailable`, `signin_denied`, `signin_timeout`,
`nothing_to_copy` and `cookies_refused`. The service sends `site_signin_requested{request, workspace,
site, project?, approved?}` to the profile host's connection, which asks the
person and answers there with `answer_site_signin{request, allow, scope?,
cookies}` (SDK: `ProfileHost::next`, `allow_site_signin`, `deny_site_signin`):
the site's cookies as the profile store exports them, a leading dot on the
domain of one that includes subdomains. `site_signin_ended{request, reason}`
tells it when a request ends. Scopes:

- `this_time` (the default): the requesting workspace and site. It ends 2
  minutes after the workspace's last agent connection closed, after 24 hours,
  or on revoke. Any agent token of the workspace holds it, a
  `resume_session` token too, so an MCP reconnect keeps it.
- `site`: the requesting workspace and site, until revoked.
- `project`: every site, for any workspace whose agent reports the same
  project, until revoked. Only for a request that reported a project.

A later request an approval covers comes with `approved` set to its scope:
the profile host exports with no prompt. The service writes the cookies into
the workspace's Chromium context, or has the app write them into a WebKit
workspace's own store, and reads them back. The reply,
`site_signin{scope, copied, refused}`, counts the cookies the workspace now
holds as the profile does and names the rest, a cookie of another site
included. In Chromium, a cookie whose exported expiry is over 400 days away is
written with its 400-day cap and counts as copied when it holds that capped
expiry. Otherwise it answers `host_unavailable` (no profile host),
`host_gone`, `signin_denied`, `signin_timeout` (60 s), `nothing_to_copy` (an
empty export) or `cookies_refused` (every cookie refused). Firefox workspaces,
WebKit ones before macOS 14 and the person's own windows answer `unsupported`.

A copy owns the cookies it confirmed; a later confirming copy takes them
over. The owner token lists approvals with `list_site_signins` and ends one
with `revoke_site_signin{approval}`. Once an approval ends, revoked or run
out, no copy starts under it, one still waiting is discarded, and the cookies
it owns are deleted from their workspaces, whatever their value now, and from
a sleeping browser's saved cookies. A delete that fails is tried again at
the workspace's next copy or approval end. A copy that has not written yet
writes nothing once its requester, the profile host or its approval is gone,
and one whose requester hangs up or whose write fails takes back what it
wrote. Copying never syncs anything back.

A WebKit workspace's store outlives the app. When an approval ends while no
app hosts the workspace, its cookies stay on disk until the next app hosts it,
which deletes them before any tab loads. An app that cannot delete them is
disconnected and gets none of the workspace's tabs. Approvals end with the service, so a
project's space loses its copied sign-ins the same way after a service
restart, and the agent asks again. For this, `spaces.json` lists the copied
cookies' names, domains and paths, never their values. Any other WebKit
workspace ends with the service or its session, and its store is deleted with
the copied cookies in it: at once by a running app, otherwise by the next one.

#### Saved-login fill for a joined agent

An agent joined to a window on the person's profile fills a saved login into
a password field, or its username into a username or email field, with
`fill_login{tab, ref}` (SDK: `Client::signin().fill_login`, feature `signin`, MCP
tool `fill_login{tab, ref}`, CLI `clast-browser fill-login TAB REF`). MCP and
the CLI print who was filled and `[secret]`, and add what to do next to
`forbidden`, `no_saved_login`, `stale_ref`, `approval_ended` (retry),
`signin_denied` (do not retry) and `signin_timeout`. The
password never reaches the service: the reply, `login_filled{site, username,
value, field?}`, carries the literal `[secret]` for a password field and the
username for a username field (`field` is `username`, and absent for a
password), and the journal, events and snapshots never hold the password. Only a join grant's connection in a profile window may call it;
a workspace token, a host token or any other window answers `forbidden`.

It takes two host calls around one optional prompt. `bind_login{ref}` (hosts
that declare `fill_login`) resolves the field, which must be a password field
or a username or email field of the top document: an input whose
autocomplete is `username` or `email`, a `type=email` input, a text or tel
input in a form that also has a password field, or a text or tel input whose
name, id or autocomplete hint matches `user|login|email|account|identifier`.
A search box or comment field is none and answers `not_interactable`. It reads
the committed origin and document revision itself,
remembers the element under an opaque `binding` and answers `login_bound{binding, origin,
site, usernames, field?}`, the saved logins for the origin and never a password;
`field` is `password` (the default when absent) or `username`. With
none, the agent gets `no_saved_login`. Otherwise the service asks the profile
host with `login_fill_requested{request, workspace, grant, name, site, project?,
approved?, usernames, field?}` (`field` as in `login_bound`; the app tells the
person a username step fills the username now and the password on the next
page) and the person answers with `answer_login_fill{request,
allow, scope?, username?}` (SDK: `ProfileHost::next`, `allow_login_fill`,
`deny_login_fill`); `login_fill_ended{request, reason}` ends it. With several
saved logins, `username` must be one of the listed ones. The service
remembers the username chosen per grant and site while the grant lives. A fill
of either field kind that a covering approval allows uses it with no prompt
while it is still saved; with nothing remembered and several logins, it asks,
even when approved. A project approval remembers per site as well. A request ends like a site sign-in: `signin_denied`,
`signin_timeout` (60 s), `host_unavailable`, `host_gone`.

Just before filling, the service checks that the grant and the approval still
hold, then sends `fill_login{binding, username}`. The host rechecks the tab,
origin and revision and that the bound element is still connected, else
answers `stale_ref` and fills nothing, and fills the password from the
Keychain itself into a password field, or only the username into a username
field. The reply is `login_filled{site, username, value, field?}`: `value` is
the literal `[secret]` for a password and the username for a username field.

On an identifier-first sign-in, call `fill_login` on the username field, then
on the password field of the next page: the person is asked once and the
second fill uses the same login. Only the Mac app's profile windows declare `fill_login`. Its
Snapshots hide password values, including fields the browser marked as
passwords before the page revealed them. On Chromium and hosted WebKit, a copy
the page keeps after the field is gone reads `[secret]` too, in names, text and
the hosts and URLs of the page and its frames, for the last 256 values the tab's
password fields held. A value of 1 to 3 characters is then hidden only where it is all of a
text or parameter. The start of a password is not recognised: a page that copies
`Hunter2` while `Hunter22` is being typed shows it in snapshots and the journal,
as the label `Password` is also the start of `Password1`. The journal hides the same values, also ones no call typed.
On WebKit the Mac app hides them itself and does not tell them to the service,
which only learns that they changed, for [`since`](#only-what-changed), and how the
page's address may be shown. Events still give the service the page's real address
and title, which can hold a copy, so it asks the app how to show each before a reply
has it. A text of a WebKit snapshot that is cut off at 256
characters does not end in the start of one either. With a workflow's secrets, and
in the journal, a name, value or description there with a hidden password in it is
hidden whole, and so is what follows the origin of an address with one.
A workflow's `text` conditions, and saved steps that find an element by role and
name, look in the snapshot, so they do not find such a value; `url` conditions
use the tab's real address. On Chromium and hosted WebKit, and for a personal
Chromium tab that the Mac app shares, tab info, tab lists, workflow reports and the
notice that a tab was loaded again, also as an event, hide the same values in URLs and
titles, and so do dialogs, the addresses in notes, the errors of calls on the tab
and of workflow steps, `inspect`, and the summary of a performance trace on Chromium.
Element anchors hide them too. While the app is gone, or takes more than 2 seconds
to answer, an address shows only its site and a title nothing, unless the app hid
something in the same text before. An app that starts again does not know what the
fields held: only such a text is still hidden then. An app from before it could be
asked shows them all. An error of a tab that closed meanwhile keeps its code, and its message says
only that the tab closed. The person's app reads its notes with the real
address, and so does an app that shows and drives tabs for them. A tab that a
page opened hides what the tab it came from held too. The other events, the
watch window and the history show the page as it is. For test accounts,
`clast-browser workspace --show-revealed-passwords` enables revealed values
in snapshot, console and tab replies and in errors for the new workspace. Set `CLAST_BROWSER_TOKEN` to that
workspace's token to use it from the CLI or MCP. The journal skips explicit
snapshot replies in these workspaces. A `text` condition that only a revealed
value meets is `[secret]` in the journal, also when it names a part of the value.

Approvals share the site sign-in store and its scopes, with a kind and the
grant that asked: `this_time` and `site` cover the same grant and site,
`project` any grant reporting the project, and only fills. A site sign-in
approval never covers a fill, nor the reverse. `this_time` ends 2 minutes
after no connection held the grant, after 24 hours, or on revoke; every fill
approval ends with its grant. The owner token lists and revokes them with
`list_site_signins` and `revoke_site_signin`; an entry has `kind`
(`site_signin` or `login_fill`) and, for a fill, `grant`.

### Firefox workspaces

On Linux an owner can create a workspace on the pinned Firefox with
`create_workspace{engine: "firefox"}`. In the SDK, pass
`WorkspaceOptions::new(WorkspaceEngine::Firefox)` to `Client::create_workspace_on`.
Agents use it like any workspace: open, navigate, snapshot, click, type, fill,
press, select_option, screenshot, console and network work, and replies name
the engine `firefox` in their identity. The owner can watch and drive its tabs,
as the Linux window does, and [pick an element](#element-picker). Every other
operation (pointer, paste, upload, history, notes markers, Chromium trace and recording)
answers `unsupported`. On other systems the whole engine answers `unsupported`.

It is a hosted workspace whose host the service starts itself: a
`clast-browser firefox-host` process runs Firefox headless over WebDriver BiDi
and connects with the workspace's host token, which the reply leaves empty so
no client can host it. The first workspace downloads Firefox (see
[docs/firefox.md](firefox.md)); the create call waits up to 60 seconds for
the host to attach and otherwise answers an error and cleans up. When Firefox
or the host process dies, the workspace ends: its calls answer
`host_unavailable` at once, and the host process and Firefox are stopped. Ending
the workspace or the service stops them too.

### Joining by approval

An agent with no token asks to join the window a person is looking at.
When several windows are accepting requests, MCP picks the one that was
focused most recently.

By default (`sessions.auto_allow_join = "on"`) the join is granted at once,
also into a window on the person's profile, where the agent can use the sites
the person is signed in to, and into a project's own space. The window shows a
short notice naming the agent. The prompt protects
nothing: the socket and `owner-token` are readable only by your macOS user,
so any process running as you could skip it. With
`clast-browser config set sessions.auto_allow_join off` (applies to the
next join) the person sees the request above the page and clicks
**Allow** or **Deny**, and an unanswered request ends `join_timeout`.
Either way the grant is listed and revoked like any other. If a shell is connected and no window accepts
requests, MCP returns `not_joinable`. The CLI joins the same way and keeps
its grant for later runs (see [Use it from an agent](#use-it-from-an-agent)).
**File → Manage Approved Agents** lists and revokes grants, and **File →
Copy Workspace Token** provides a token for manual configuration.

It connects with `pair` instead of `hello` (SDK: `Client::pair`), which allows
these calls:

- `list_joinable`: the workspaces open to join requests (id, window title,
  last focus time), most recently focused first, and whether any host app is
  connected. A connected host that lists nothing means the person has not
  allowed joining.
- `open_browser`: asks the Mac app, or [the app registered in its
  place](#another-app-as-the-visible-browser), to open a window without taking focus.
  The reply acknowledges the request. The window advertises itself through
  `list_joinable` once ready. With neither, the service replies
  `unsupported`.
- `request_join{workspace, name, project?}`: with auto-allow, returns a grant
  token at once; otherwise waits for the person's answer. A grant token comes
  on that connection only; otherwise `join_denied`, `join_timeout` (60 s,
  prompt only), `host_gone` or `not_joinable`. `project` is the agent's
  project path (SDK: `Client::request_join_from`); MCP and the CLI send
  their working directory. Like the name, it is client-chosen: a label for
  the person and the key of an "always for this project" approval.
- `request_join{…, project, own_space: true}` (SDK:
  `Client::request_own_space`): asks the same window for the
  [project's own space](#a-projects-own-space), with the same approval. The
  reply's `workspace` is the space. Without the Mac app, or before macOS 14, it
  is `unsupported`. A service that knows the field says `own_spaces: true` in
  `list_joinable`; an older one would offer the window, so check first (the
  SDK does).

The person's app holds the host token. It makes the workspace joinable with
`set_joinable{title}` for as long as that connection lasts, reports focus with
`focused`, sees `join_requested`, `join_ended` and (unprompted) `joined`
events on its subscription (agents' subscriptions never do), and answers
with `answer_join{request, allow, scope?, own_space?}`. `own_space` puts the
agent in its project's own space or in this window, whatever it asked for
(SDK: `Browser::allow_join_in`); absent, it gets what it asked for. A request
ends `host_gone` when no host subscription is left or the advertising
connection closes, and ends when its asker hangs up. `list_grants` and
`revoke_grant` manage approved agents; revoking closes the grant's connections
and its token stops working. Each grant to the window has a `mark`, a color and
a two-character glyph the service assigns. For the host token, `list_tabs`
gives each tab the `agent` that opened it or last acted in it (grant id, name
and mark), and its subscription gets `tab_agent` when that changes. When a
grant ends, its tabs lose their `agent`. A grant reaches the workspace like the workspace
token and survives reconnects until revoked, unless its scope ends it first:

- `this_time`: ends when no connection has held the grant for 2 minutes
  (long enough for an MCP reconnect), after 24 hours, or on revoke.
- `project`: lasts until revoked, and a later `request_join` reporting the
  same project joins with no prompt and a `joined` event, replacing the
  project's grants no connection holds. Only for a request that reported a
  project. Revoking any of the project's grants ends them all. It covers
  later requests for the same thing only: an approval of a request for the own
  space never admits one for the window, nor the reverse.

`list_grants` in any window includes the grants to own spaces, marked
`own_space`. Revoking one cuts its agents off and leaves the space.

"This time" counts wall-clock time, including while the Mac sleeps.

#### A feature in an agent's workspace

A feature is a program of its own, such as a bug reporter, that works with
the tabs of an agent's workspace. It asks to join like an agent, with
`request_join{workspace, name, role: "feature"}` (SDK:
`Client::request_feature_join`), and its grant connects with the role
`feature`. The person is always asked: neither `sessions.auto_allow_join`
nor an "always for this project" approval admits a feature, a feature
cannot be approved "always" (`bad_request`), and it never gets an own
space. The window's prompt and the menu bar name it "The feature …", and
**Manage Approved Agents** lists it with "Feature". `join_requested` and
`list_grants` carry `role: "feature"`; the field is absent for an agent. The
host approves a feature with `answer_join{request, allow: true, role:
"feature"}` (SDK: `Browser::allow_join_in` with `JoinRole::Feature`): an approval that does not
name the request's role is `bad_request`, so an older app that shows every
request as an agent's cannot let a feature in. A service that knows features
says `features: true` in `list_joinable`; an older one would admit a feature
as an agent, so the SDK checks first and answers `unsupported`.

Revoking a feature's grant closes its connections and event streams, and a
reconnect with its token is `unauthorized`; the workspace's agents keep
working. The roles only limit mistakes. They do not protect against a
malicious program running as the same user, which can read the owner token.

Where no window would answer a request, for example on a server, the owner
lets a feature in by naming it: `issue_grant{session, name, role: "feature"}`
(SDK: `client.browser().issue_grant(..)`, feature `browser`) answers
`joined` with the grant's token, and the grant lasts until revoked or the
workspace ends. Running it is the approval. It accepts `feature` and `app`.
A workspace a window makes joinable, or one on the
person's profile, is `forbidden`: the person approves there. The owner lists
and revokes a session's grants with `list_grants{session}` and
`revoke_grant{grant, session}`; without `session` the owner gets
`bad_request`, and a workspace token that names one gets `forbidden`.

```sh
clast-browser sessions grant w2 "Bug reporter" --role feature  # prints only the token
clast-browser sessions grants w2        # grant role name
clast-browser sessions revoke w2 g3-1a2b3c4d
```

The token is a secret. Pass it to the program through its environment.

#### An app in an agent's workspace

An app grant adds `watch`, `watch_clip`, `drive`, `drive_end` and
`watched_dialog` for the workspace the owner names. Issue it with
`issue_grant{session, name, role: "app"}` or
`clast-browser sessions grant ID NAME --role app`. The token connects as
`app`. The service refuses an app's `request_join` even with automatic or
remembered agent approvals.

An app gets `busy` while another connection is driving. `drive_end` or
closing the driver hands the tab back. Revoking the grant also closes its
watch streams and hands back any tab it drove. The agent's session keeps
running. The journal and, when `history.record_agents` is enabled, history
identify the app's grant.

The person writes notes through an app, so its drafts are private like a
window's: the workspace's agents cannot list, read, edit, copy or send them. They
stay in the workspace when the grant ends, and its next app connection sees them.

#### An agent in a shared tab

A live app host whose engine is `webkit` or `chromium` can send
`share_tab { tab }`. The Mac app shares a WebKit tab from its window's
workspace, and a [personal Chromium tab](chromium.md#when-the-service-reaches-a-personal-tab)
from a workspace it opens for the Chromium tabs you share or annotate. The
reply `tab_shared { code, expires_at }` carries a secret and its expiry in Unix
milliseconds. The code works once and expires after ten minutes. Sharing
again replaces an unused code. A tab with an active grant returns `busy`.

A client sends `claim_tab { code }` over a pairing connection. The service
answers `joined` with a grant ID and token, with no second prompt. Unknown,
used, expired, replaced and cancelled codes all return `invalid_code`.
Connect with the token to get the role `tab { workspace, tab }`. The SDK
provides `Client::claim_tab`, `browser().share_tab` and
`browser().stop_sharing`; `claim_tab_grant` on a pairing connection returns
the grant instead of a connection.

With `notes: true`, `share_tab` also names the tab's notes that the person
has not sent, or sent and no agent took on. The reply counts the drafts in
`notes` (SDK: `share_tab_with_notes`). Drafts stay private until an agent
claims the code: the claim then sends them with the text they have by then, as
`note_send` does, so agents that joined the window see them too. Drafts written
after the code was made stay private, and so do all of them when the code
expires, is replaced or is cancelled. The Notes panel's **Copy for Agent** asks
for this; the tab menu's does not.

A tab grant reaches the notes that came with its code and what the person sends
on its tabs after the claim, edits, replies and reopened notes included. Other
notes sent there before stay out of its reach, with their captures and history.
A group includes only notes the agent can read. If its id is hidden, the oldest
visible member supplies the id. One visible member appears on its own.

To the person's clients, the window and an app's grant, `note_list` marks an
open note `unreached` when no tab grant reaches it: the agent it went to is
gone, or the one there now came later. A note on a tab whose notes an agent of
the whole workspace claimed is never marked. An agent that joined the window
reads a marked one all the same. `shares_changed` on their event stream says that a tab grant came or
ended, so that they read the notes again. `note_send_again{note}` (SDK:
`send_note_again`) sends an open note to every agent that has its tab now, with
a new request revision.

For the host token, `list_tabs` gives each tab `shared_with`: every agent that
has it from a code, for the tab or for one whose page led to it, first to last.
`shares_changed` says to read that again too.

An agent claims a code with the MCP tool `claim_shared_tab{code}`, which
replaces the server's workspace with the tab grant for every later call and
returns the notes waiting on the tab, or
with `clast-browser claim [CODE]`, which prints
`export CLAST_BROWSER_TOKEN=...` for the CLI and keeps nothing; without
CODE it reads the code from stdin. The CLI prints the waiting notes on stderr;
answering them needs the MCP tools. Neither asks the person. Check the exit
status before using the output, and pass the code on stdin to keep it out of
the process list: `out=$(printf %s "$CODE" | clast-browser claim) && eval "$out"`.
Once the grant ends, MCP refuses every later call with `unauthorized`
until another code is claimed; it does not join or create a workspace in its
place. The [`/clast-browser` command](#the-clast-browser-command)
takes `claim CODE` as its argument.

The grant reaches the shared tab and tabs opened from it after you copy it,
including further descendants of those tabs. The tab keeps the person's
sign-ins. An agent can visit another site in the tab and act there as the
person if they are signed in.
The host and owner see the shared tab in the grant listing, where `connected`
says that an agent has a connection open now. It covers grants only, not an
agent that uses the workspace token. The host
gets `tab_agent` with the grant when the code is claimed and without it when
sharing stops. The Mac app's tab menu reads the listing to offer **Copy for
Agent** or **Stop Sharing**. The journal
attributes actions to the grant ID and role.

`stop_sharing { tab }` cancels any unused code and ends the tab's grant.
The host can also revoke the grant by ID. Closing the shared tab, losing
its host, or ending the workspace or service ends access. Revocation
closes the grant's connections and streams and cancels in-flight calls.
Reconnecting with the token returns `unauthorized`. The host's
`takeover` pauses changes to the tab and `hand_back` restores them.

| Operation | Owner | Host | Agent | Feature | App | Tab grant |
| --- | --- | --- | --- | --- | --- | --- |
| Create workspaces, list sessions, settings, history | yes | - | - | - | - | - |
| Issue, list and revoke a named session's grants | yes | - | - | - | - | - |
| Tabs: open, read, act, list, subscribe | - | yes | yes | yes | yes | scoped read, act, list and subscribe |
| Watch and drive headless tabs | yes | - | - | - | own workspace | - |
| Attach and answer a workspace's file requests | named session | own workspace | - | - | own workspace | - |
| Draw or clear an overlay (`set_overlay`, `clear_overlay`) | - | - | - | own grant layer | own grant layer | - |
| Take a tab over, record a clip | - | yes | - | - | - | - |
| Make joinable, answer joins, list and revoke grants | - | yes | - | - | - | - |
| Share a tab, stop sharing | - | yes | - | - | - | - |
| Ask for the person's site sign-in (`request_site_signin`) | - | - | yes | - | - | - |
| Fill a saved login (`fill_login`) | - | - | approved grant only | - | - | - |

| Tab grant operations | Result |
| --- | --- |
| `list_tabs`, `subscribe`, `note_list` | Lists and streams only the shared tab and its descendants, and the notes in its reach on them. |
| `tab_info`, `snapshot`, `inspect`, `check_accessibility`, `screenshot`, `picked_anchor`, `lookup_anchor` | Allowed on those tabs, subject to engine capabilities. Recording clips is host-only. |
| `close_tab`, `navigate`, `set_viewport`, `emulate_media`, `emulate_device`, `back`, `forward`, `reload`, `stop` | Allowed on those tabs. Closing the shared tab disconnects its grant. |
| `click`, `type`, `press`, `fill`, `select_option`, `paste`, `upload`, `pointer`, `answer_dialog`, `key_down`, `key_up` | Allowed on those tabs, subject to the normal controls and capabilities. |
| `upload_start`, `upload_chunk`, `upload_discard` | Stage or discard an upload on the caller's connection. |
| `open_tab`, `select_tab`, `pick_start`, `pick_cancel`, `request_human` | Forbidden. A page can still open a descendant. |
| `console`, `network`, `network_messages`, `response_body`, `request_details`, `scripts`, `site_brief`, `chromium_trace_start`, `chromium_trace_stop`, `chromium_record_start`, `chromium_record_stop` | Forbidden. |
| `workflow`, `run_saved`, `receipt`, `evidence` | Forbidden, as is attaching an action ID to a request. |
| `watch`, `watch_clip`, `takeover`, `hand_back`, `drive`, `drive_end`, `watched_dialog` | Forbidden. |
| `set_overlay`, `clear_overlay` | Forbidden. |
| `note_ack`, `note_ack_at`, `note_answer`, `note_answer_at`, `note_image`, `note_round_image`, `note_pick_image`, `note_claims`, `note_claim`, `note_release` | Allowed for the notes in its reach. |
| `note_create`, `note_send`, `note_edit`, `note_pick`, `note_pick_discard`, `note_follow_up`, `note_reply`, `note_resolve`, `note_reopen`, `note_send_again`, `note_link`, `note_unlink`, `set_note_markers` | Forbidden. |
| `attach_profile`, `request_site_signin`, `answer_site_signin`, `list_site_signins`, `revoke_site_signin`, `fill_login`, `answer_login_fill` | Forbidden. |
| `attach_app`, `answer_app_request`, `detach_app` | Forbidden. The subscription can report path-free file activity for the shared tabs. |
| `list_joinable`, `open_browser`, `request_join`, `share_tab`, `claim_tab`, `stop_sharing`, `set_joinable`, `focused`, `answer_join`, `list_grants`, `revoke_grant`, `issue_grant` | Forbidden. |
| `create_workspace`, `create_lent_workspace`, `create_person_workspace`, `resume_session`, `settings`, `stats`, `list_sessions`, `list_waiting`, `list_session_tabs`, `journal_list`, `journal_show`, `journal_save`, `history_list`, `history_delete`, `history_clear`, `report_context`, `end_session`, `cancel_end`, `list_dev_servers`, `revive_session`, `workspace_capabilities`, `usage`, `get_browser_app`, `set_browser_app` | Forbidden. |

The agent column covers the workspace token, a resumed token and an
approved grant. A pairing connection lists joinable workspaces, opens
the browser, asks to join or claims a tab.

A window on the person's profile advertises with
`set_joinable{title, profile: true}` (SDK: `Browser::set_profile_joinable`).
A join there that is approved with no scope or let in by
`sessions.auto_allow_join` lasts `this_time`, and grants from before the
window was on the profile end when it advertises. Copying a site's sign-in to
another workspace and filling a saved login still ask each time their own
approval does not cover. A workspace token the person copies by hand keeps
full access: handing it out is the approval.

- No host, or a call that never reached it: `host_unavailable` (retry later).
- A change (navigate, back, forward, reload, click, type, open or close a
  tab) that was sent and got no answer, because the host dropped or missed the
  call's deadline: `outcome_unknown`. It may have run; it is never retried.
  A read that gets no answer is `host_unavailable`. A host that stays silent
  past the grace period after a missed deadline is dropped.
- An earlier document supplied the ref, or the document changed before
  the host could use it: `stale_ref`.
- Tabs keep their id, URL, title and revision while no host is connected. A
  host that attaches again gets one `open_tab` per tab; the next call on a
  tab reports `reloaded` and its revision is new. Nothing is replayed.

On macOS, [mount a hosted tab in an AppKit window](view-hosting.md#native-view-api-655)
with `clast-browser-view`. The runnable sample walks through mounting,
resizing, focusing, inspection in Safari and closing the tab.
The [macOS shell](../crates/shell/README.md) creates a hosted workspace by
default and can approve an agent to work in the visible tab.

Hosted WebKit supports Back, Forward, Reload and the element picker. It
reports page-initiated navigation, title and history changes to subscribers.
Send Stop from a separate SDK connection to interrupt an active load.
Sleep runs in the tab's queue, captures a viewport still and cancels any
active pick before releasing the native view. The next page call wakes the
tab and reloads its URL.

## Test

```sh
cargo run -q --manifest-path scripts/check/Cargo.toml   # the checks your change needs
cargo test --locked                                     # every test that needs no window
cargo run -q --manifest-path scripts/check/Cargo.toml -- window             # all window tests (macOS)
cargo run -q --manifest-path scripts/check/Cargo.toml -- window page_view   # one of them
```

The window tests open real windows, so plain `cargo test` leaves them out;
[AGENTS.md](../AGENTS.md#gates) says when a change needs them. `--help` after
`--` lists the command's options.

Run the suite as one `cargo test` from the repository root. Workspace members
enable different subsets of `clast-browser-sdk` and `tokio` features, so
running `cargo test -p` on one crate builds a separate feature set and adds
disk and compile overhead per worktree; filter with `cargo test --locked --test <name>`
from the root instead.

`crates/service/tests/integration/fake_engine.rs` runs the SDK, socket and service against
the in-memory fake engine; `crates/service/tests/integration/hosted.rs` does the same for
hosted workspaces, with the fake engine behind an `sdk::host` connection. `crates/service/tests/acceptance.rs` starts the real
service with real Chromium against the pages in `fixtures/`, served from the
test. `crates/engine/tests/dependency_direction.rs` keeps the crate graph to
`sdk → protocol ← engine ← engine-chromium`, with the service depending on
both `engine` and `protocol`. The engine uses the protocol's `Capability`
type. CI runs format, lint and these tests on Linux for every pull request.

## Licences and advisories

The workspace is Apache-2.0 and ships as a binary, so dependencies may use
only the permissive and file-level copyleft licences in `deny.toml`. RustSec
vulnerabilities, unsound crates and yanked versions fail the check too, as do
unmaintained direct dependencies. Both scripts resolve the Linux and macOS
graphs, so a Linux runner also checks the macOS-only shell crates. They run on
Linux (x86_64, aarch64) and Apple silicon Macs; the tools publish no Intel Mac
build.

```sh
scripts/licenses.sh check     # cargo deny check licenses advisories
scripts/licenses.sh notices   # writes target/THIRD-PARTY-NOTICES.md
```

CI runs both in the `licenses` job on every change and weekly, and
uploads the notices as an artifact. `scripts/release-package.sh` ships
`target/THIRD-PARTY-NOTICES.md` with LICENSE and NOTICE in every release
archive; any other distributable must ship it too. A
crate that bundles assets under a licence its manifest omits gets a `clarify`
entry in `about.toml`. The `gpui-kit-assets` entry adds the ISC licence of the
Lucide icons the macOS shell bundles; until that crate is in the graph,
cargo-about warns that the entry matches nothing.
