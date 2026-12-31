# Watched page view: which process hosts it

> This record predates the standalone Browser project. Its issue numbers
> refer to the original design work and do not link to issues here.

It closes the open item "Outside the shared service" in
[embedded-view-prototype.md](embedded-view-prototype.md): how the service drives
a tab whose view lives in the person's app.

**Status:** approved by the owner on 2026-11-19 (#661). Implemented in
#676; "As built" at the end
lists where the code differs from the text above.
#655 builds on it.

## Decision

The shell process hosts the page view. The service stays the one authority.

1. **The shell hosts the view.** It creates the WKWebView in its own window and
   runs the WebKit engine (#654)
   in-process as a library on that view. The service never holds a WKWebView
   for a watched tab.
2. **The service is the authority.** It authenticates, mints tab ids, keeps the
   page revision (#659) and
   the notes (#664), fans
   events out (#658) and
   answers agents as it does today. A new backend, `engine-hosted`, implements
   the existing `Engine` and `Context` traits by forwarding each call to the
   host. The service picks the engine per workspace. Today
   `Service<E: Engine>` (`browser/crates/service/src/lib.rs:110`) is generic
   over one engine, so that changes.
3. **The host connection is a second connection on the same Unix socket.** The
   SDK allows one outstanding request per connection
   (`browser/crates/sdk/src/lib.rs:99`), and the host must receive calls while
   the shell's normal client connection is busy. The host side is part of the
   public SDK (`sdk::host`), so the shell keeps no private access and any other
   embedding app can host a view too.
4. **The host scope is the workspace, not the tab.** A session uses one engine,
   so a hosted workspace has exactly one host at a time. The person browses in
   a hosted workspace. The app holds the workspace's host token; an agent
   joins with the workspace token the person hands over (for example
   `CLAST_BROWSER_TOKEN`) or by asking and being approved (#814). Both see
   the same service tab ids.
   In visible MCP mode, if no host is connected, the pairing client calls
   `open_browser`. The service sends `open` over `browser.shell.sock`,
   starting the shell with `--background` first if needed. The shell opens a
   window without activating the app. MCP waits for it to advertise and
   then uses the existing `request_join` flow.
5. **The picker is an engine call.** `pick{tab}` returns
   `{ref, revision, rect, label}` from the same per-document ref map as
   snapshots. The shell's UI calls it on its ordinary SDK connection, the
   service forwards it to the host, and the overlay runs in the page. The ref is
   a normal ref the agent can act on, and the shell creates the note with the
   #664 op. On headless Chromium `pick` is `unsupported`. A future Linux or
   Windows view backend implements it the same way.

**Deciding reason.** macOS has no public API to show one process's view inside
another process's window (see "Where the tab lives" in the prototype note). The
view therefore has to live in the process that shows it. Hosting the engine
there and keeping authority in the service gives one tab id space, one revision
and one set of notes for the person and the agent.

## Rejected alternatives

**B, the service hosts the WKWebView and the shell displays it.** This is the
alternative this design rejects. The routes left are private CALayerHost or
remote-layer APIs, or a screencast. The owner ruled out a screencast stand-in on
2026-11-19. Private APIs are unsupported and can change in any macOS release.

**C, the shell is its own engine and agents reach watched tabs through the
shell.** This splits workspace authority between two daemons. Tab ids,
revisions and notes would have two owners. It also breaks the rule that the
visible browser is built on the public SDK only.

## Protocol messages it adds

All additions are new variants or new fields. The `ClientMessage` enum in
`browser/crates/protocol/src/lib.rs` gains `HostHello`. Existing `Hello` and
every current client, agents included, are unchanged.

| Message                 | Direction        | Key fields                                    | Purpose                                                                                          |
| ----------------------- | ---------------- | --------------------------------------------- | ------------------------------------------------------------------------------------------------ |
| `HostHello`             | client to server | `protocol`, `token`, `engine`, `capabilities` | Opens a host connection with the host token. Answered with `Welcome{role}` or `Rejected{error}`. |
| `create_workspace` (op) | client to server | `engine?: "hosted"`                           | Makes a hosted workspace. Default is the service's own engine. Owner token as today.             |
| `pick` (op)             | client to server | `tab`                                         | Starts the picker. Needs the engine capability `pick`.                                           |
| `HostCall`              | server to host   | `id`, `tab`, `revision?`, `deadline`, `call`  | Forwards one engine call. See below.                                                             |
| `HostReply`             | host to server   | `id`, `revision`, `result` or `error`         | Answers one `HostCall`.                                                                          |
| `HostEvent`             | host to server   | `tab`, `event`                                | Reports what happened in the view. See below.                                                    |

`call` is one of `open_tab{url}`, `close_tab`, `navigate{url}`, `back`,
`forward`, `reload`, `stop`, `snapshot`, `click{ref}`, `type{ref,text}`,
`screenshot{area}`, `console`, `network`, `pick`, `set_markers{markers}`, `wake`.

`revision` on a `HostCall` is the document the caller expects. The host checks
it immediately before acting and answers `stale_ref` or `stale_revision`
instead of acting on a newer page.

`Client::notes().set_note_markers(tab, note_ids)` replaces one tab's marker set.
The service resolves the notes against the current snapshot and sends the
host a revision with a non-empty set of anchors. It retries after a stale
revision with a fresh snapshot. A second race returns `stale_revision`.
An empty request clears the markers. Either form is safe to retry after a
timeout.

The reply reports the state when the host applies the set. `drawn` lists
notes with a badge in the viewport. `hidden` lists connected anchors with
no badge because they fall outside the viewport, have no visible box or
have CSS visibility other than `visible`. `missing` lists notes with no
resolved, connected anchor on the tab. When a hidden element drops out of
the snapshot, its pinned ref still works in the original revision. Across
revisions, resolution depends on a matching snapshot path. An element only
the picker named is found by the DOM anchor the pick recorded (#821): a
host that declares `anchor` answers `find_anchor` with the one element whose
path from the nearest uniquely-id'd ancestor still leads to an element with
the same tag, text and heading or label context, while the number of such
lookalikes is unchanged. Off its path, only an element that had no lookalike
is found. A removed element never hands its note to a lookalike, and the
service uses the anchor only on the note's own origin.

WebKit draws the badges in a click-through AppKit `NSView` above the
`WKWebView`'s page content. Only the geometry comes from the isolated world.
A badge sits above its element, or below one at the top of the view, and
badges that would overlap go side by side, then into another row.
Badges sit above page modals and the picker label, ignore overflow clipping
in inner scrollers and do not account for `pageZoom` or element fullscreen.
The host clears them on document replacement, including back or forward
restores. Geometry updates can show, move or hide a badge after the reply.

The service's own Chromium tabs draw the badges on the shared overlay instead
(see [Notes](reference.md#notes)). Firefox and older hosts without the
`markers` capability answer `unsupported`. A new SDK calling this op on an older service gets
`bad_request`, as with other unknown ops. `PROTOCOL_VERSION` is unchanged.

`event` is one of `committed{url, revision_hint}`, `title`, `load_state`,
`view{mounted|asleep}`, `closed`, `opened`. A host sends `opened` for a tab it opened
on its own (a popup; the app's WebKit tabs name it `p`, a random number per host and the native tab id), with an id it chose (not `t` and digits, at most 64 bytes),
and with `opener` set to the id of the tab whose page opened it when it knows (optional; `list_tabs` shows it only when the service has that tab);
the service then expects `committed` and `title` for it. The service turns every `committed` (agent,
person or script navigation) into the #659 revision and fans it out on the #658
stream. The revision is assigned by the service and ordered before any later
result on that tab.

A service ends the connection of a host whose event it cannot read. A newer
event therefore goes only to a service that names it in the `events` of the
`host` role in `Welcome`; `HostSender` leaves it out otherwise. The first is
`popup_refused`: the tab's page tried to open a tab and was refused.

At most one host is live per workspace. A second `HostHello` gets
`Rejected{host_taken}`.

New error codes:

| Code               | Meaning                                                                                                    |
| ------------------ | ---------------------------------------------------------------------------------------------------------- |
| `host_unavailable` | The host was unavailable or failed to confirm a retry-safe call by its deadline.                           |
| `host_taken`       | The workspace already has a live host.                                                                     |
| `outcome_unknown`  | A mutation was sent but no reply came (host dropped or timed out). It may have run; never retried for you. |
| `stale_revision`   | The page changed since the revision the caller named. The host did not act.                                |

`stale_ref` already exists in `ErrorCode`.

## Shared state

| State                     | Owner              | Notes                                                             |
| ------------------------- | ------------------ | ----------------------------------------------------------------- |
| Tab id                    | Service            | Minted by the service. Person and agent use the same id.          |
| Tab metadata (title, URL) | Service            | The shell caches it. It survives the host.                        |
| Refs                      | Host, per document | Die with the document. Snapshots and `pick` share one map.        |
| Page revision             | Service            | Assigned from the host's `committed` events.                      |
| Notes                     | Service            | The shell creates them with the #664 op. They survive the host.   |
| Live document state       | Host               | Form input, scroll. Lost when the shell quits or the view sleeps. |

## Lifecycle

**View sleeps (#671).** The
host tears down the native view and keeps a still. Refs die with the document.
When an agent calls a sleeping tab, the service sends `wake`. The host rebuilds
and reloads the view and replies `reloaded`. The service emits the existing
`Notice::Reloaded` and a new revision.

**Shell quits or crashes.** Tabs keep id, URL, title and notes in the service,
marked host-gone. Agent calls answer `host_unavailable`. A mutation in flight
when the host dropped answers `outcome_unknown`. When a host reattaches, the
service sends `open_tab{tab, url}` per tab and emits `Notice::Reloaded` and a
new revision. Live document state is lost.

**Hung shell.** Each `HostCall` carries a deadline, and the service times it
out. A timed-out read or marker replacement answers `host_unavailable`.
A timed-out mutation (navigate, back, forward, reload,
click, type, open or close a tab) answers `outcome_unknown`, because the host
may still run it; retrying could submit a form twice. The host skips any call
whose deadline has passed. After a grace period the service treats the host as
dropped.

**Memory budget.** Hosted tabs count in `usage`, but the service cannot unload
them. Sleep is host-driven (#671).

### Shell idle sleep

The macOS shell sleeps background tabs after 11 minutes. Set
`CLAST_BROWSER_TAB_IDLE_SECS` before launching the shell to change the timeout
in seconds. Set it to `0` to disable both timed and memory-pressure sleep.
macOS warning and critical memory-pressure events advance the sweep, in order
from the least recently active tab. The selected tab, loading views, loopback
and `*.localhost` pages, tabs whose page waits for a download's place or a
file, and tabs with unresolved notes (including drafts) stay awake. Before teardown, WebKit reports the view's media playback state.
The shell keeps playing views awake and skips sleep if playback state is
unavailable.

Sleeping tabs show a moon icon in the tab strip. Selecting one shows its
saved viewport, scaled to fit. The shell requests the page through the SDK,
so the service reloads the saved URL,
increments the revision and reports `Reloaded` as it does for an agent.
The still stays visible until the replacement view is ready. Sleep discards
live page state such as unsaved form input.

The AppKit fixture exercises the held reload, the saved viewport, title and URL
preservation, and the localhost, note and media exemptions. Run it on a
logged-in Mac from `browser/`:

```sh
cargo test --locked -p clast-browser-shell --test tab_sleep
```

### Measuring 20 tabs

In a logged-in macOS desktop session, run from `browser/`:

```sh
python3 -B scripts/measure-tab-sleep.py
```

The harness takes the shared desktop lock and opens 20 fixture pages in a
fresh shell process for each of three trials. It verifies the tab counts
and waits 10 seconds before each sample.
Each JSON record includes the physical footprint of the shell and its
attributed WebKit WebContent, GPU and Networking processes. The fixture
daemon and the rest of the machine are outside the total. Keep other WebKit
launches quiet during the run so attribution by responsible PID and process
age stays specific to the fixture.

## What this means for the tickets

- **#654: rewrite as a
  hostable library.** It runs in an app process with an AppKit run loop,
  marshals calls to the main thread (`Context` is `Send + Sync`), accepts an
  externally parented view and can run unparented. Its first acceptance test
  checks unparented and occluded behavior (tripwire 1 below). The harness is a
  minimal host app, not the service. Capabilities as before.
- **New ticket: host protocol.** The host messages, `engine-hosted`,
  per-workspace engine selection in the service and `sdk::host`. Blocks #655.
  Tested with the fake engine as the host, so it runs on Linux CI.
- **#655: the "app-side
  bridge" is the host connection.** The API becomes `mount(tab, parent,
bounds)`, `set_bounds`, `focus`, `devtools` and `unmount`, not a
  free-standing view id. Add a two-client test: agent and shell see the same
  tab id and revision across navigation, sleep and host loss. The public API
  stays engine-neutral.
- **#658,
  #659,
  #664: fit as written.** For
  hosted workspaces the service assigns the revision from host `committed`
  events.
- **#671: wording fix.** Its
  text says tab metadata "stays in the shell". Change it to "stays in the
  service; the shell caches it".
- **#656: stays open.** A CEF
  or WebView2 view reuses the host role unchanged. A screencast would need no
  host.

## Watchable workspaces (owner decision)

The owner chose (a) for v1 on 2026-11-19.

**A hosted workspace is the only watchable one on macOS.** A workspace is
watchable only if it was created hosted. An agent's existing headless Chromium
workspace cannot be switched to a visible view later, because a session uses one
engine. "Show me what the agent is doing" on macOS means the agent works in the
person's hosted workspace from the start.

- **(a) Accept this for v1. Recommended.** v1 is person-first browsing with
  agents joining. It costs nothing to build.
- **(b) Add a hand-off later.** "Open this URL in a hosted workspace" opens the
  page in the person's view without carrying state (cookies, form input, scroll).

## What would change it

1. **WKWebView cannot be driven reliably while unparented or occluded.** If
   snapshot, screenshot or JavaScript-event input fail, agents lose the tab
   whenever the person hides it. The host would then have to be a
   service-spawned helper, and this decision reopens. #654's native fixture
   checks this in both states.
2. **A supported public macOS API embeds a WKWebView owned by another process,
   with working focus, input and overlays.** Then B wins.

## Council

Quick panel: Claude Fable 5.2 (asked for medium, ran at low) and GPT-6.2 Astra
(medium). Both chose A. Ruling by the main session (Claude Opus 5.5), merging
Fable's structure with Astra's guards. Strongest dissent, held by both seats:
agent liveness now depends on a GUI app's main thread, so a hung or closed shell
stalls every agent call on hosted tabs, and hosted tabs get none of the
shared-browser saving. The timeouts and `host_unavailable` bound the stall; they
do not remove it.

## AppKit host fixture (#654)

`WebKitContext::view` returns the open tab's `WKWebView` on the AppKit main
thread. The host sets its frame and can add it to its own `NSView` hierarchy
or remove it. The context owns navigation and its delegate. Closing the tab
detaches the view.

Two programs run it. Both pump AppKit on the main thread and run engine
calls on a Tokio worker. `context_fixtures` keeps its views in no window, so
`cargo test --locked` runs it: it navigates, snapshots, captures a rendered
PNG, clicks and types with the view unparented. Such a view gets script
messages, timers and a call's typed input, but no focus events and no
animation frames. `native_fixtures` needs the desktop:
`cargo test --locked -p clast-browser-engine-webkit --test native_fixtures`
in a logged-in macOS session drives the same page with the view visible in a
host window and fully covered by a second opaque window. It checks
`NSWindow.occlusionState` before and after the covered run, then verifies
that closing the tab removed the view from the host.

The native picker fixture delivers AppKit mouse events to the owned view and
checks the resulting `Context::events` stream. It uses the same counter,
pointer-events and modal fixtures as Chromium. `PageView` takes a person's
buttons while a pick runs, so WebKit gets none of them. The page-world probe in
`context_fixtures` checks that both the controller and its message handler
are absent and that synthetic DOM input leaves the pick active.

The native pointer fixture (#817) places points on `pointer.html` with the
shared geometry scripts and sends AppKit mouse events straight to the view
in a window that is not key: a dragged box reads back from the canvas as
trusted, and a hover and a click land on their points (`context_fixtures`
checks that refusals name their cause). The fixture clicks a point clipped by two nested scrollports and
checks wheel scrolling over both an inner scroller and page content.
After placement scrolls, it waits for the frame with that scroll, up to 1 s, or
150 ms in a hidden page, before it maps and checks the final points: WebKit
takes a wheel by the last frame it has, so an earlier one is lost. WebKit reads
`buttons` from the hardware through `+[NSEvent pressedMouseButtons]`, so
for its own events the engine answers there with the button it holds. It sends a
hover as a left-button move with no button held, since WebKit passes a
buttonless move in a page whose window is not key only to its scrollbars.

A page's HTML drag makes WebKit ask its view for an AppKit dragging session,
which follows the window server's cursor. For a drag that began with the
engine's press, the view starts none: `engine-webkit/src/drag.rs` makes the
dragging destination and source calls itself, at the points of the next
pointer events. While a held move is on its way to a page, which may start a
drag with it, the drag pasteboard's name finds a private pasteboard in this
process: WebKit looks it up without saying for which view. The person goes
first: while they hold their button in any page, the name is their pasteboard
and the engine's held moves wait. After such a drag WebKit ignores left-button
moves until the next press, so hovers go as right-button moves with no button
held. The native drag fixture checks drops, refused drops, takeovers,
detaching, navigation, a drag out of a frame, the wait for the person and the
error for a drag WebKit does not hand over on `drag.html`.

Pointer coverage uses page zoom 1 and the left button. After a live host
reattaches, the fixture checks that pointer calls with the old screenshot's
observation return `stale_ref` with the old ref and `geometry_changed` with
a fresh ref. Neither call reaches the page, and a fresh screenshot's
observation lets the click land on the reattached view.

The AppKit host declares `pointer_hold` for left-button holds across calls.
`release_pointer` releases the button at the last point the view received.
AppKit releases the button before removing the view from its parent or
window. After host loss, the service queues `release_pointer` for any tab
whose press may still be held, ahead of the reopens. The release succeeds
when the replacement has no view for that tab yet.

It also declares `key_hold`: `key_down` and `key_up` carry one key's name, and
`release_keys` releases every held key under the same rules as
`release_pointer`, after it. A held modifier goes into that view's later key
and mouse events and its `click` calls only. The native fixture checks that
another tab and a person's key press do not see it, and that a Control-click
opens no menu.

It also declares `response_body`, apart from `network`: a host from before
that call cannot parse it, so the service answers `unsupported` itself for a
host that does not declare it.

A host that runs a tab's calls one at a time, in the order they come, declares
`tab_order`, as Firefox's does. It cannot give back a call it was sent. So the
service keeps a page load, `stop`, `close_tab` or `set_viewport` until the host
has answered the tab's earlier calls, except screenshots of the viewport, and
refuses it when a person takes the tab meanwhile. The tab's later calls wait
behind it. A `close_tab` comes sooner while the host opens the tab: when the
client of that `open_tab` is gone before the host answered it, and when a tab
that had lost its view is closed while it opens again. The host should then stop
the load, not finish it first, and run the close before the tab's calls that
wait.

A host whose `close_tab` ends a load or an open still under way in the tab, and
goes before the calls that wait for it, declares `close_ends_load`, as the Mac
app's WebKit host does. The ended call answers `unknown_tab`, after the close.
Such a host gets every `close_tab` at once, also the one for an `open_tab` whose
client is gone. A host that declares neither name does not get that one, because
it could run the close before the open.

A host that puts the pages of idle tabs to rest by itself, and wakes one before
a call that needs it, declares `freeze`, as Firefox's does. It also gets `wake`
for a tab that is not asleep: when a person takes the tab or a workflow starts
in it, and again and again for every tab of a session that has to stay awake
without calls. Each `wake` runs the page again and starts its idle time over.

A host that declares `drive` can get a person's input for one tab while it still
handles an input for another, as when the first one's page hangs. Each input
must reach its own tab. An input with `undo` closes what the person left open
in a tab, such as a composition or a held button. It can come after they went on
to another tab, so it must not leave the focus in this one. Only a host that
also declares `pick_extend` gets a click with `extend` (Shift held during a
pick); any other gets a plain click, because it could not read the field. In the
same way only a host that declares `drive_press` gets a `press`: the Ctrl and
Shift held with the button, or the middle button. Without it a press goes out as
a plain one, and a middle click is refused.

The fixture checks typed `Unsupported` errors for trace and recording.
Request mocking is outside the engine and socket APIs. The fixture checks
WebKit's full capability list. A typed mock rejection has no callable
operation to exercise.

## As built (#676)

- The picker is the existing `pick_start`/`pick_cancel` pair (#666): they
  forward as the host calls `pick_start` and `pick_cancel`, and the result is
  the host's `picked`/`pick_cancelled` event, relayed on the `subscribe`
  stream. There is no `pick{tab}` op.
- `HostCall.deadline_unix_ms` is the moment the service stops waiting, in
  Unix milliseconds. The host is on the service's machine (a Unix socket), so
  the wall clock is shared and the time a line spends unread in a full socket
  counts; a host skips a call once the clock passes it (`HostCall::expired`).
  The call also carries `remaining_ms`, measured at the write, which the SDK
  counts from receipt on its monotonic clock, and `deadline_mono_ms`, the
  same moment on the machine-wide monotonic clock (`CLOCK_MONOTONIC`,
  `CLOCK_UPTIME_RAW` on macOS; `protocol::monotonic_now_ms`). A wall clock
  that steps back cannot revive a call, even one still unread in the
  socket (#704). The field is optional, so protocol 3 is unchanged: an
  older host ignores it and a host falls back to the other bounds without it.
- Revisions: the host sends its own revision (`HostReply.revision`,
  `committed.revision_hint`, `picked.revision`). The service reports it plus a
  per-tab base, which a reattaching host raises to the tab's last revision, so
  a tab's revision only grows. `HostCall.revision` uses the host's numbering.
  The service sends it with `click`, `type`, `fill`, `select_option`,
  `upload_chunk`, `upload`,
  `is_visible`, `describe`, and `inspect`, `press` and `paste` with a ref,
  rooted snapshots, element screenshots and `set_markers` with anchors.
- `engine-hosted` depends on `protocol` as well as `engine` (the host call and
  event types are its interface); it does no I/O. The service owns the host
  connection, and its per-workspace choice is an enum context wrapper.
- The first version forwards `open_tab`, `close_tab`, `navigate`, `back`,
  `forward`, `reload`, `stop`, `snapshot`, `click`, `type`, `press`, `fill`,
  `select_option`, `paste`, `place` and `mouse` (for `pointer`), `answer_dialog`, `screenshot`, `console`, `network`, `pick_start`, `pick_cancel`, `find_anchor`,
  `set_markers` and `wake`. A host that declares `upload` gets a file input's
  files as `upload_chunk` calls of at most 1 MiB before base64, since one
  `upload` may carry 100 MB and a message holds 64 MiB, then one `upload` that
  names each file, its type and size and sets the input. `upload_discard`
  frees the chunks of an upload that failed or whose client went away. The
  host gets contents, never a path. A host that declares `locate` also answers
  `locate` (the first element a CSS selector matches, as `found`; a
  selector that does not parse answers `bad_request`) and `is_visible`
  (as `visible`), so workflow selectors and waits run as on Chromium. A
  host that declares `describe` answers `describe` with the label, text
  and test id of the element behind a ref (as `described`), which the
  service puts in an agent change's audit event; without it, the event
  names the element by role and name only. A host that declares `inspect`
  answers `inspect` with what `crates/engine/src/inspect.js` read of the
  element, as JSON (as `inspected`, without it when nothing matches); the
  service hides credentials in it. With the element's accessible `name`, the
  script also answers whether that name holds a password field's value, which
  the service is not told. A host that keeps what password fields held declares
  `hide_held` and answers `hide_held` (as `hidden`) with the texts of a reply, each
  as clients may see it: an `address`, a `title`, an `error` or what the `page` says.
  It answers at once, before the calls that wait for the tab's page, and gives the
  texts back as they are for a tab it has not opened. A call that runs for an agent
  with a grant names it (`grant`). A host that declares `grant_ended` gets
  `grant_ended`, which names no tab, once such a grant ends. It takes that agent's
  pointer off whichever tab shows it, and calls of that grant that still run do not
  bring it back. It does so also when the call's time is up. A host whose cookie store is the
  workspace's alone declares `site_cookies` and answers `copy_cookies` (as
  `cookies_copied`) and `delete_cookies`. Both name no tab, and the host
  finishes them before it starts a later call. A newly attached host that
  owes a delete gets no other call until it answered; one that fails a
  delete, or does not declare the capability, is dropped. A window on the
  person's profile never declares it. An element `screenshot` reply can include
  `element: { rect, style, content }`: the frame from the same geometry
  helpers as `place`, and the content box in the CSS-scale PNG. The
  service binds that frame to the tab, ref and revision to make the
  observation. Older hosts omit the optional field. Response bodies and the
  Chromium traces and recordings answer `unsupported` on a hosted workspace.
  Takeover works with any host: the service keeps the lease itself.
- Hosted refs include a scope and document revision (`e1~0.2`). A ref from
  before a document change, hand-back or reattach answers `stale_ref`.
  If the document changes between dispatch and the host's revision check,
  the service also reports `stale_ref` for ref-based calls.
- A call counts as sent once the connection begins writing it, not when it is
  queued. A caller that gives up first takes it back, and a call whose time is
  out is never written, so `host_unavailable` always means it did not run. A
  mutation that was begun and not answered is `outcome_unknown`. The service
  reads and writes a host connection independently, so a big reply and a big
  call cross without waiting on each other; a slow write only holds up the
  calls behind it, which expire on their own and are skipped by the host. A
  host that stops answering, or stays on one write past the deadline and the
  grace period, is dropped whatever else it sends. A waiting call is held in
  the host's state, not the queue, so a caller that gives up or a host that goes
  frees its payload at once. A host's lines
  may be up to 64 MiB (page captures), framed in one pass; a client's stay at
  1 MiB.
- A tab and its host agree on what exists: a tab whose open never left is
  removed when its host drops, before a replacement can be told to reopen it;
  one whose open may have run stays and is reopened. A tab the host refuses to
  reopen, or answers `unknown_tab` for, is closed (`tab_closed`). Whatever takes
  a tab away also takes back a reopen still queued for it, and an abandoned
  open drops its call and its tab in one step. A host that
  has not answered its reopens by the deadline plus the grace period is dropped,
  whatever else it sends.

## Native view API (#655)

`clast-browser-view` provides the platform-independent `ViewHost` interface
for apps presenting service tabs. Its macOS implementation, `AppKitHost`,
takes an AppKit `NSView` parent and bounds in that parent's local points.
The origin is bottom left in a non-flipped parent and top left in a flipped
parent. The y-axis increases upward and downward, respectively. It uses
`sdk::host` to serve the workspace on a second connection and maps the
service tab IDs to the in-process WebKit views.

- Connect on a Tokio runtime while the main thread pumps AppKit. Use an
  ordinary SDK client with the same host token to open, navigate, read
  or close the tab.
- On the main thread, call `mount`, `set_bounds` and `focus` with the SDK
  `Tab`. Call `unmount` to detach it with its document still live. Calling
  `unmount` again on that live view succeeds as a no-op.
- Call `devtools(tab, true)` on macOS 13.3+ to make the mounted view
  inspectable. In Safari, select the app's page in **Develop → Inspect Apps
  and Devices**. Disabling inspection or unmounting closes its inspector.
  [Apple’s WKWebView inspection API](https://developer.apple.com/documentation/webkit/wkwebview/isinspectable)
- An app can explicitly call `sleep` to keep a PNG still and release the
  native view. The next SDK page call rebuilds it and returns a new revision
  and a `Reloaded` notice. A page call racing with `sleep` can receive
  `host_unavailable` if the view went to sleep before the call ran. That
  call is safe to retry. Idle policy and presenting the still in the shell
  are part of #671.
- Call `take_view_events` once on the host to receive `ViewEvent::Attached`
  and updates from connection time. On `Ready(tab)`, dispatch `mount` to the
  AppKit thread if the app wants to show that tab. This event also arrives
  when an agent wakes a view or the daemon reopens a tab on a replacement
  host. `Slept(tab)` signals that the native view was removed and the service
  tab is still open. If the receiver reports `Lagged`, reconcile with the
  SDK's tab list and mount the live views the app wants to show.
- Dialogs (#820): a host that declares `dialogs` sends `dialog_opened`
  (kind, message, prompt default) and `dialog_closed` events. A call that
  opens a dialog is answered with the error `dialog_open` after the
  `dialog_opened` event. The service reads that answer as "this call opened
  it" (the call ran, and the agent gets a `dialog_open` result) only when the
  `dialog_opened` event arrived while the call was in flight; if a dialog was
  already open before the call, the same error is a refusal and nothing ran.
  A dialog the page opens on its own can also come between the call and its
  input: the host then answers with `refused: true` (`HostSender::refuse`),
  and the service takes it as a refusal. A service from before `refused`
  ignores it; a host from before it is read by the event's timing alone.
  A page that opens a dialog while it loads, in answer to `open_tab` or to
  the reopen on a replacement host, is the same: the host reports
  `dialog_opened`, then answers the open with `dialog_open`; the open
  succeeded, so the tab stays, with its id and its dialog. A call that is
  answered `dialog_open` with no dialog reported at all is an ordinary
  engine error. The service refuses later changes to the tab
  without sending them (reads still go to the host, which may refuse them
  with `dialog_open` too) and sends `answer_dialog { accept, text }`. For a
  prompt, `accept: true` with `text: None` must answer the default text the
  prompt shows; `text` is ignored for other dialogs and when dismissing. A
  host with no dialog open answers `no_dialog`. A host gives each dialog an
  `id` in `dialog_opened`, and `answer_dialog` sends it back as `dialog`: with
  another dialog open meanwhile the host answers `no_dialog` too and leaves
  that one. Both are optional, so that an older host or service still works;
  an answer can then reach a dialog that replaced its own. `AppKitHost` declares
  `dialogs` and reports `alert`, `confirm` and `prompt`, not `beforeunload`.
- `AppKitHost` declares `select_tab` (#813). Input to a view in no window
  first parks it in a backstage window of the engine's own
  (`park_for_input`, #189), on AppKit right before the input. The view keeps
  its size and stays there until the app mounts it, it sleeps or it closes.
  A view no agent acts in stays detached, where WebKit throttles it. Call
  `set_page_area` with the size you mount tabs at, so a tab opened in the
  background starts at it. The service answers input to a sleeping tab with
  `view_not_mounted` instead of waking it. An agent's `select_tab`
  arrives as `Select(tab)`: show the tab and mount its view without
  activating the app or moving keyboard focus. The call answers once the
  view is in a window and fails with `view_not_mounted` after 5 seconds; an
  app that ignores the event keeps showing what the person chose.
- Dropping the host frees its views and closes its host connection. An app
  receives `Closed` after draining the event stream when the host disconnects.
  It can attach a new host with the same token and take its new receiver.

The host processes each tab's forwarded calls and local sleep requests in
order. Stop can interrupt an active navigate, back, forward or reload on
the same tab. The load returns `navigation_failed` with `load stopped`.
The tab's queue resumes once both calls settle. Other tabs can answer while
a navigation is in flight.

Stop only interrupts a load that has reached the native view. If a load is
queued behind other work on the same tab, Stop can queue behind it. Stop can
also reach WebKit before a load whose host call is still checking the tab's
revision, and then it has no pending load to interrupt.

WebKit publishes a main-frame commit as it happens. The host also forwards
title and same-document changes from the native view, including changes
initiated by the person or the page. Same-document updates keep the revision
and can carry `can_go_back` and `can_go_forward` on the hosted `url_changed`
event. When an older host omits those fields, the service keeps its previous
history flags. An older service ignores the optional flags and can keep stale
Back and Forward availability after a same-document traversal.

The host also reports each main-frame load, whoever started it:
`navigation_started` when WebKit starts it, `load_state` `complete` when it
finishes, and `navigation_failed` when it fails, is stopped, or its view
closes, sleeps or loses its content process first. The tab's latest load
is part of its sequenced metadata, and the host derives these events from
the difference to what it last published. A load's start therefore
precedes its commit, its completion follows it, and no event repeats. A
load that WebKit abandons for a newer one reports no end of its own: the
newer load ends the loading state. If the host falls behind and loses
updates, it republishes each awake tab's current metadata, so a load that
started and ended unseen still reports both. Hosted WebKit reports no
`loading` or `interactive` state.

While WebKit still reports that the view is loading, metadata refresh skips
same-document changes. A load that never finishes can leave `pushState`,
title and history changes unpublished. Same-document Back in that state
can wait for the navigation timeout.

`AppKitHost::answer_files` lets the app answer the downloads and file pickers
of the host's tabs (#533). It returns the events, under service tab ids, and
the handle that answers them. The service has no part in it. A download that
WebKit makes of a main-frame load ends that load with `load_state` `complete`
and no commit. A tab a page opened only to download closes with `closed`, and
the tab that opened it asks. Until the app calls it, WebKit cancels both and
shows an attachment it can display, as for an agent session the app hosts.

The host advertises history and pick. Start and cancel the picker through the
SDK. The host forwards the result or cancellation with the service tab ID
and translates a pick's revision from its native view.
Sleeping a view cancels its pick before marking the tab asleep. Closing the
tab discards its pending pick. If the host disconnects, the service reports
`pick_cancelled` for each outstanding pick before any replacement host
opens the tabs. An overflow in the native picker stream disconnects the
host so the service can settle those picks and the app can reattach.

### Sample and native acceptance

From `browser/` on a logged-in macOS desktop, start a daemon in a temporary
state directory.

```sh
demo_dir=$(mktemp -d /tmp/clast-embedded.XXXXXX)
echo "$demo_dir"
cargo run --locked -p clast-browser-service --bin clast-browserd -- \
  --socket "$demo_dir/browser.sock" --state-dir "$demo_dir"
```

Once the daemon says it is listening, use the printed directory in
another terminal. Press Return at each prompt. The sample opens the
counter fixture by default. Pass a third argument to open a different URL.

```sh
demo_dir=/tmp/clast-embedded.REPLACE_ME
cargo run --locked -p clast-browser-view --example embedded -- \
  "$demo_dir/browser.sock" "$demo_dir/owner-token"
```

The acceptance harness uses SDK clients and a real daemon. It checks
navigation across tabs, history and Stop, page-initiated navigation, native
picker input, AppKit resize and focus, inspector opt-in, view sleep and wake,
and host disconnect and reattach. It checks pointer refusals with a
pre-reattach screenshot observation, then reads a canvas pixel from a fresh
CSS-scale element screenshot and clicks it with the new observation. It
also verifies that a resize makes that observation return `geometry_changed`.
With inspection enabled, it checks for listening TCP sockets in the fixture
and daemon process trees.
The check covers processes reachable via parent PID. WebKit XPC helpers
parented by launchd fall outside those trees.

```sh
cargo test --locked -p clast-browser-service --test embedded_view
```

## Hidden WebKit tabs (#23)

The Mac app is to host headless WebKit tabs with no window the person sees,
and show the same live view later. WebKit counts a view as hidden when it is
in no window or its window is not on screen, and then throttles the page.
Measured on macOS 27 with `fixtures/hidden.html` over 15 s per placement:

| Placement of the view                                   | Timer ticks/s (10 asked) | Frames/s |
| ------------------------------------------------------- | ------------------------ | -------- |
| No window                                               | 0.6                      | 0        |
| Offscreen window, never ordered in                      | 0.9                      | 0        |
| 1-point transparent window, ordered in, ignores mouse   | 9.7                      | 59.6     |

The ticket needs 1 Hz or more, so the first two rungs of its fallback ladder
fail and the third holds. `clast_browser_engine_webkit::Backstage` is that
window: alpha 0, never key or main, above normal windows so they cannot
occlude it, and on every Space. Each parked view keeps its own frame, so the
page lays out at its real size inside the 1-point window. Mounting a parked
view anywhere else takes it out; nothing reloads. Each parked view has a window
of its own: in a shared one, two agents typing at once took the first
responder from each other, WebKit cleared the other page's caret, and its
typing failed.

The backstage alone does not keep full speed. WebKit marks a page visually
idle when WindowServer reports that the app's windows stopped changing, or
when the view is covered (`PageClientImplMac.mm`, `isVisuallyIdle`). In
10-second windows over 600 s soaks, an unswitched page ran:

1. Full speed (about 10 ticks/s, 60 frames/s) for the first 30 to 60 s.
2. Then 1 s timer alignment and frames capped near 30 per second.
3. During user idle, after a further 3 to 8 minutes, 0.7 to 0.9 timer
   ticks/s and 6 to 9 frames/s: WebContent drops its own activity and App
   Nap takes it (`WebPage::isThrottleable`).

The owner allowed private WebKit API on 2026-11-28. Every tab now gets
the switches WebKitTestRunner and Playwright use (`unthrottle.rs`):
occlusion detection off, hidden-page timer throttling off, process
suppression off, and the public `inactiveSchedulingPolicy = None`. Each is
applied only if the running WebKit has it and it reads back as set; a
missing one leaves tabs throttled, logs once and shows in
`hidden_throttling()`. Covered, with those switches, timers held 9.4 to 9.7
ticks/s and frames 29 to 60 per second for 600 s. macOS 27.2 ships WebKit
625, which still caps frames at 30 per second once the windows stop
changing; WebKit 627 gates that on the occlusion switch.

Not rendering costs nothing; hiding does not save anything. On a busy page
a parked tab used as much CPU as one in a visible window, and a tab in no
window used about a tenth, with no frames at all.

`crates/engine-webkit/tests/hidden_host` is the acceptance check: two tabs in
two contexts parked under a screen-saver-level opaque window hold 5 timer
ticks/s and 20 frames/s in every 10 s window, fetch over HTTP, render a
non-flat screenshot and take a click and typing with no key window. Showing
one moves its view into a window and keeps its page state, and the process
is never activated. That a tab gets every switch (`hidden_throttling()`
reports full) needs no window: `context_fixtures` checks it. `hidden_host`
runs 10 s by default;
`CLAST_HIDDEN_SECONDS=600 CLAST_NATIVE_WINDOW_LIMIT_SECS=900` is the ticket's
10-minute soak, over the 600 s a test may keep the desktop by default. User
idle, display sleep and a locked screen are checked by hand.

### The app as engine host

New workspaces on macOS default to `webkit`, even with no visible window.
To request it explicitly, pass `WorkspaceOptions::new(WorkspaceEngine::Webkit)`
to `Client::create_workspace_on`.
A WebKit workspace is hosted by the Mac app, like a Firefox workspace is
hosted by a process the service starts. The service hands the host token to
the app as one `host <token>` line on the app's one-instance
socket (`browser.shell.sock` beside the service socket), never on a
command line or in the environment. When no app answers, the service starts
`clast-browser-shell --engine-host` from beside its own binary
(`Contents/MacOS` in the bundle), in its own process group. That mode runs
windowless and never active, like `--background`, and sends the line again
once the app listens. The app attaches one `AppKitHost` per workspace and
parks each tab's view in its backstage (`AppKitHost::park`). A later launch
of the app opens a window in the same process. The workspace is refused if
the app does not attach within 60 s.

The person can register [another app](reference.md#another-app-as-the-visible-browser)
for this. The service then uses that app's program and socket instead, with no
flag of its own, and keeps each store with the app that made it.

An explicit WebKit request off macOS returns `unsupported`. Starting a new
host on macOS requires a graphical login session and the
`clast-browser-shell` binary beside the service, or a registered app. When WebKit
is unavailable,
the call reports the cause and how to choose Chromium explicitly
(`engine: "chromium"` or `--engine chromium`). The app can also be the
person's existing shell, and outlives the service.

**Showing a parked tab.** The service lists a WebKit workspace as hosted,
so it offers no stream of its tabs. The app knows which workspaces it hosts
out of sight (the host's welcome names the workspace) and offers their open
tabs in the sidebar's Browser sessions section, like a headless session's.
Watching one mounts the same live view in the page area, over the window's
own tab; Stop watching or choosing a window tab parks it again, and so
does dropping the window's shell. Nothing reloads and the page keeps running in both places. The
person uses the shown page directly, as a window tab; taking it from the
agents first, as a watched Chromium tab does, is not built yet. An agent's
`select_tab` does not show a parked tab yet either. The native sessions
test (`crates/shell/tests/native/sessions.rs`) checks show and park.

**Site data and a quitting app.** Each WebKit workspace keeps its cookies
and site storage in a persistent WebKit data store of its own (macOS 14+),
named by a random 128-bit id the service picks and sends on the host line
(`host <token> <store>`). If the app quits or crashes, the workspace's next
call hands it to an app again, starting one when none runs, with a fresh
host token (the service keeps none) and the same store. The new host opens
every tab again by its URL, and the pages find their logins. A call that
reaches the service before it notices the lost host answers
`host_unavailable` and can be retried.

Ending the workspace deletes its store: the service tells the running app
with `forget <store>`, after any handoff under way. Only that request
deletes a store. A closed host connection does not, since it may be a host
the service dropped for missing a deadline, whose workspace it hands to an
app again. The app opens the store before it attaches, and the service
waits for the attach (or its deadline) before it sends `forget`, so a store
is never opened after it was forgotten. The app clears the store's data
before deleting the files,
since a store object a closed view still holds keeps cookies in memory.
With no app running at the end, the next app is told. `spaces.json` in the
state directory names the store of each running workspace before an app opens
it. A workspace ends with its service, so the next service, also after a kill,
has an app delete every store it finds there. While the file cannot be
written, only a running app is told, and a store can stay on disk. An app
answers `forget` with `gone` only once WebKit removed the store, and with
`kept` when it could not within 20 s; the service drops a store from the file
only on `gone`. A store an app kept is tried again by the next app, when it
registers. The service tells the app apart from ending the session, so a slow
removal holds up no end.

`crates/service/tests/integration/webkit.rs` covers the handoff, the second handoff and
`forget` with a stand-in app, and `crates/service/tests/integration/spaces.rs` the stores
left for the next app; `crates/shell/tests/engine_host.rs` covers the real
app, started by a real daemon, including a login kept across a killed app,
the store gone after the workspace ends, and the one a killed service left.

### App Nap in the bundled app

macOS naps only bundled apps, so the checks above, which run bare binaries,
cannot see it. The ignored test
`the_bundled_app_keeps_a_hidden_page_running_while_idle` in
`crates/shell/tests/engine_host.rs` runs a built bundle instead:

```sh
scripts/mac-app.sh --no-install
CLAST_APP="$PWD/target/release/Clast Browser.app" \
  cargo test -p clast-browser-shell --test engine_host -- --ignored --nocapture
```

Its daemon starts the bundle's app with `--engine-host`, and a hidden page
must hold 1 timer tick/s and keep drawing in every 10 s window for
`CLAST_HIDDEN_SECONDS` (600 by default). On 2026-11-28 (macOS 27.2, the
bundle of `fc368c5`), all 60 windows held 9.4 to 9.7 ticks/s and 47 to 60
frames/s. A build that also held an `NSProcessInfo` activity against App Nap
measured the same, so the app takes none: the backstage window counts as
visible, and App Nap leaves apps with a visible window alone. The person
was using the Mac during that run. User idle, display sleep and a locked
screen remain the hand-run checks named above.
