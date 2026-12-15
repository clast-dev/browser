# Reuse check: agent-browser

> This record predates the standalone Browser project. Its issue numbers
> refer to the original design work and do not link to issues here.

**Read:** [vercel-labs/agent-browser](https://github.com/vercel-labs/agent-browser)
at commit `53384771fbafc261ba67608ac806dd5aa70b84f0` (2026-11-15, v0.43.0),
Apache-2.0. All paths below are relative to that repository at that commit;
browse them at
`https://github.com/vercel-labs/agent-browser/blob/53384771fbafc261ba67608ac806dd5aa70b84f0/<path>#L<line>`.
Nothing was built, run, forked, or added as a dependency.

## Ruling: write fresh

No agent-browser code enters `browser/`: no dependency, no fork, no copied
files. Every crate is written by us. agent-browser is a reference for ideas
only (see "What to take as ideas").

**Deciding reason.** What defines our service, workspaces isolated per client
and no raw CDP, sits in exactly the parts of agent-browser that would have to
be replaced: the daemon is one session owning one browser behind one lock,
the socket has no authentication, and Chromium listens on a TCP debugging
port (questions 1 and 2). Depending on the crate is not possible at all
(question 3).

The one separable part, snapshot rendering and ref resolution (about 3,300
non-test lines in `cli/src/native/snapshot.rs` and `cli/src/native/element.rs`),
was considered for copying and rejected. Its ref behaviour contradicts #610
(role/name fallback on stale refs), it is written against a WebSocket CDP
client we will not have, and copying it would tie the centre of our engine to
a 0.x project that changes several times a week. Writing it ourselves costs
roughly 3–5 days more on #610 and leaves no foreign code to track.

**What would change the ruling.**

- Upstream publishes a library crate exposing snapshot and refs over a client
  trait with a stable version: reconsider depending on that crate for
  `engine-chromium`'s snapshot only.
- Our own snapshot is clearly worse than agent-browser's on the real pages in
  the token-cost measurement: study the specific cases upstream handles and
  port those ideas, still not the files.

## The five questions

### 1. Several isolated contexts for different clients in one daemon?

No. One daemon serves one named session and owns at most one browser:

- `run_daemon(session)` binds one socket path per session name
  (`cli/src/native/daemon.rs:33`, `:101`) and builds one `DaemonState`
  behind one `tokio::sync::Mutex` (`daemon.rs:236-243`).
- `DaemonState` holds a single `browser: Option<BrowserManager>`, one
  `ref_map`, one event tracker, one recording and tracing state
  (`cli/src/native/actions.rs:563-608`).
- Every connection on the socket shares that state; each command takes the
  global lock (`daemon.rs:576-628`, lock at `:621-627`). Commands from all
  clients are serialized.
- Browser contexts exist only as a window feature inside the one session:
  `handle_window_new` calls `Target.createBrowserContext`
  (`actions.rs:12167-12190`). They are not bound to a client and share the
  session's ref map and active-page pointer (`BrowserManager`,
  `cli/src/native/browser.rs:490-520`).

Sharing one Chromium across sessions is possible only by pointing several
daemons at the same browser with `--cdp`/`--auto-connect`
(`cli/src/flags.rs:1023`, `:1141`), and each of them then holds the full
browser-level CDP connection. Workspaces would mean restructuring
`DaemonState` and every handler in the 24k-line `actions.rs` that reads it.

### 2. Limiting a client to its own context without raw CDP?

No, on three counts:

- **The socket has no authentication.** `handle_connection` parses each line
  as JSON and executes it (`daemon.rs:576-628`); there is no token or
  identity check. Access control is the socket file's location
  (`cli/src/connection.rs:112-129`, `XDG_RUNTIME_DIR` or `~/.agent-browser`).
  On Windows the daemon listens on a TCP port derived from the session name
  (`daemon.rs:371-398`, `:748`).
- **Raw CDP is handed out by design.** The `cdp_url` command returns the
  browser WebSocket URL (`actions.rs:3525`, `:6483-6489`); `inspect` proxies
  DevTools for the active target (`actions.rs:6491-6500`).
- **Chromium itself listens on a port.** It is launched with
  `--remote-debugging-port=0` (`cli/src/native/cdp/chrome.rs:467`) and
  discovered via `DevToolsActivePort` (`chrome.rs:916`, `:992`), so any local
  process that can read the profile directory can attach to every tab.

Our service must launch Chromium with `--remote-debugging-pipe` and hold the
only CDP connection. That rules out reusing its launch code and its
WebSocket-only `CdpClient::connect(url)` (`cli/src/native/cdp/client.rs:386-390`).

### 3. Snapshot/ref and batch code as a library, or CLI-only?

CLI-only as shipped. The snapshot/ref part could be separated, but we do not
copy it (see the ruling).

- The crate has no `[lib]` target and no `lib.rs`; every module is private
  under `main.rs` (`cli/Cargo.toml:1-11`, `cli/src/main.rs:1-22`). The
  crates.io entry `agent-browser` has a single version from 2026-03-14; the
  product ships through npm. There is nothing to depend on.
- **Snapshot:** `take_snapshot(client, session_id, options, ref_map,
frame_id, iframe_sessions)` (`snapshot.rs:336-343`) depends only on
  `CdpClient`, its CDP types, and `element.rs`. It covers iframes, cursor-
  interactive elements without ARIA roles (`snapshot.rs:502`, `:826`),
  hidden-input promotion (`:1116`), and compact rendering (`:1409`).
- **Refs:** `RefMap` (`element.rs:27-240`) keys refs per document
  `(page session, frame)` to backend node ids, keeps a monotonic counter
  across invalidations (`element.rs:228-236`), and is cleared on navigation
  (`actions.rs:6390`, `:6298`).
- **Batch:** not a library and not a server feature. `run_batch` in the CLI
  process loops over commands and sends each one to the daemon separately,
  with only a `--bail` flag (`main.rs:2040-2095`, parsing at
  `cli/src/commands.rs:2077-2091`). The MCP tool `agent_browser_batch` shells
  the same path (`cli/src/mcp.rs:3891-3917`). There are no waits,
  assertions, or evidence handles as batch concepts, so nothing to reuse for
  ADR 0034's workflows.

### 4. How does the viewport stream work; could a native embedded view replace it?

Each daemon starts a `StreamServer` on `127.0.0.1` (`daemon.rs:126-151`,
`cli/src/native/stream/mod.rs:320-335`). It runs `Page.startScreencast` with
JPEG frames (`cli/src/native/stream/cdp_loop.rs:183-189`, `:566-572`) and
pushes them over a WebSocket. Input from the viewer is replayed as
`Input.dispatchMouseEvent`, `dispatchKeyEvent`, and `dispatchTouchEvent`
(`cli/src/native/stream/websocket.rs:616-669`). The only access check is
the `Origin` header, and a missing `Origin` is allowed
(`stream/mod.rs:637-649`, applied at `websocket.rs:303-308`), so any local
non-browser process can watch and drive the session.

A native embedded view replaces it rather than extends it. A screencast is
frames of a headless page plus synthetic input: no IME, no native scrolling,
no accessibility, and frame latency. ADR 0034's embedded view is a real
child view (WKWebView on macOS, phase 2), which needs an engine that renders
into a native window. Nothing in the stream module helps build that. A
screencast remains useful as a `chromium.*` capability for Linux and cloud
live views, where ADR 0034 leaves the embedding choice open; we would write
it fresh behind workspace tokens.

### 5. Release cadence and API stability

- 100 GitHub releases from v0.6.0 (2026-01-23) to v0.43.0 (2026-11-12):
  roughly two to three a week, often several patch releases in a few days
  (v0.39.3 and v0.39.4 both on 2026-10-26).
- Still 0.x. Breaking changes are listed in `CHANGELOG.md` for 0.41.0 (MCP
  tool names and inputs renamed, `CHANGELOG.md:123-129`) and 0.40.0
  (`CHANGELOG.md:147-152`), among others.
- The stable surface is the CLI command set and MCP tool catalog; there is
  no Rust API to keep stable. The commit read is itself a CDP session-matching
  fix, so even this core code is still moving.

Consequence: depending on it would mean following a fast-moving CLI, not an
API, and copied files would drift from upstream within weeks. Neither is
worth it for code we want to own.

## What to take as ideas

- **Snapshot format:** indented YAML-like lines, `- role "name" [ref=eN]`,
  with values as `: value` and an interactive-only compact mode
  (`snapshot.rs:1369`, `:1409-1452`; example in the test at `:1596`).
- **Ref lifetime:** refs are per document, die on navigation of their page,
  and the counter never resets, so an old `e3` cannot point at a new element
  (`element.rs:220-236`).
- **Untrusted content:** page text is wrapped in boundary lines carrying a
  per-process CSPRNG nonce and the origin
  (`cli/src/output.rs:6-22`, `:67-72`). Use the same shape for ADR 0034's
  "marked as untrusted" rule.
- **Wedged pages:** a tab that stops answering fails with a typed
  `page_wedged` error and is replaced (`daemon.rs:635`, `CHANGELOG.md:184`).
- **Batch result shape:** one result per step with index and success
  (`main.rs:2077-2083`). Our workflow result should extend that with step
  evidence handles.

## What to avoid

- **Role/name fallback on stale refs.** When the cached backend node is gone,
  `resolve_element_center` re-queries the AX tree by role, name, and index
  and clicks whatever matches (`element.rs:449-467`, `:695`). That is the
  "wrong click" #610 forbids. A stale ref must return a typed error.
- **One state object behind one lock** (`daemon.rs:236-243`). Per-workspace
  state with its own lock, so one slow tab does not block other clients.
- **A debugging port, a `cdp_url` command, or an unauthenticated stream.**
- **One dispatch file.** `actions.rs` is 24k lines handling every command
  for every backend through a `BackendType` enum (`actions.rs:568`). Our
  engine trait and `chromium.*` namespace exist to prevent that.
- **Client-side batch loops.** Workflows run in the service, one call per
  workflow.

## Effect on the proposed `browser/` layout

The layout in #610 holds. Three clarifications:

1. `engine-chromium` owns its own CDP client over `--remote-debugging-pipe`,
   its own snapshot renderer, and its own ref map. No `vendor` directory and
   no third-party licence text are needed.
2. Workflows are a `protocol` message executed by `service` over the
   engine trait, not a loop in `sdk` or `cli`.
3. The screencast stream, when it comes, is a `chromium.*` capability in
   `engine-chromium` exposed through the SDK. The native embedded view gets
   its own crate in phase 2; it is not a variant of the stream.
