# Clast Browser shell

The macOS shell opens a standalone browser window with tabs, an address bar,
history controls and a native WebKit page view. With a running
service, it creates a hosted workspace by default. Set
`CLAST_BROWSER_HOST_TOKEN` (and `CLAST_BROWSER_TOKEN`, the agents' token, for
**Copy Workspace Token**) to reopen an existing hosted workspace. The shell
attaches the host before it starts its SDK session, using the host token on
both connections. Only one host can attach to a workspace at a time.

When an agent joins, a short notice above the page names it. This includes a
window on your profile (macOS 14 or later), where the agent can use the sites
you are signed in to. With `sessions.auto_allow_join` off, a prompt shows its
name instead: click **Allow** to let it use the workspace or **Deny** to
decline.

In a window on your profile the prompt also names the project the agent
reported. **Allow this time** lasts until no connection has used the
approval for 2 minutes, or 24 hours at most. **Always for this project**,
offered when the agent reported a project, also lets that project's later
agents join this window with only the notice.

A feature, a program of its own that works with the agents' tabs such as a
bug reporter, always asks, whatever the setting says. The prompt names it
"The feature …" and offers neither **Always for this project** nor its own
space.

**File → Manage Approved Agents** lists the grants for this window, with how
long each lasts, and lets you revoke them. Revoking one "always" grant ends
that project's approval. **File → Copy Workspace Token** is available for
manual setup; a copied token keeps full access.

Each joined agent has a color and a two-character glyph. A tab it opened or
last acted in shows them in the sidebar, and the tab's tooltip names the agent.
The list of approved agents shows the same glyphs, so you can tell two agents
with one name apart and revoke the right one. Tabs only you used show none. An
agent's marks go when its approval ends. An agent that uses a copied workspace
token has no mark.

When an agent starts MCP with `--mode visible` and no host is connected, the
service asks the shell to open a window without taking focus. It starts the
shell with `--background` if needed. Once the window is ready, the existing
join flow applies.

The first tab opened through each approved grant selects that tab and, if
needed, brings the window onscreen without taking keyboard focus. Later tabs
from the same grant just join the tab list, even if the agent reconnects.
Click the “opened a visible tab” notification to activate the app on that
tab. If notifications are unavailable, **Show** in the window selects it.
The app only notifies, without switching tabs, when you are using the window
(it is key in the active app), when AppKit reports that ordering the window
would put it outside the active Space, or when the foreground app's system presentation
options indicate fullscreen or hide both the Dock and menu bar. Those flags
are a heuristic for fullscreen, so an app with a custom fullscreen mode may
be detected only by the Space check.

With `view.agent_open` at `notify` or `none`, a window the service asks for is
opened off screen and the app stays in the menu bar. Agents work in its tabs
all the same. With `sessions.auto_allow_join` off, their join requests are
asked in a notification with **Allow** and **Deny** and in the menu-bar item,
with the window's own default scope (“this time” on your profile). So is a
request that waits for you while the window is closed to the Dock or hidden,
whatever `view.agent_open` says. An agent that joins without asking while the
window is hidden is not announced; **Manage Approved Agents** lists it. Allow on a locked Mac
asks for your password. Without notifications, the number beside the menu-bar
icon is the only sign of a waiting agent. Site sign-in and saved-login
requests are still asked only in the window.

If the token is not a hosted workspace's host token, or the workspace has a
live host, the shell explains the refusal. Choose **Open Fresh Hosted Workspace**
to start over in the same window when the service's state directory is
available. Creating that workspace requires its owner token.

If the host disconnects, the shell does not reattach in place. To reopen a
workspace, relaunch with its host token once the old host has
disconnected. A relaunch without a token creates a fresh workspace.

The shell registers as the service's profile host at start (`attach_profile`)
and keeps the role while it runs, with no window open too. Every window you open
keeps its cookies and site storage in the one profile store the service names,
so a sign-in in one window holds in the others and in windows opened later.
Agents' own WebKit workspaces keep stores of their own; ending one never deletes
the profile. This needs macOS 14: before it the role is not taken, each window
starts signed out, and **Settings… → Profile** says so. If another shell already
holds the role, a window keeps a store of its own, as before.

The shell uses the public SDK for all service calls and the app-side
`clast-browser-view` API to present the active tab. Switching tabs detaches
the previous view and keeps its document alive.

## Run on Linux

In a Wayland session, `cargo run --locked -p clast-browser-shell` opens a
window that lists the agents' sessions, those with an open request for you
first. Choose one to watch its tab, take control and hand it back. Delete or
its **×** ends a session, and Ctrl+Z or **Undo** takes that back for 10
seconds. R or **Revive** brings back a settled one. The window
does not start the service itself, but its connection starts one set up with
`clast-browser install-service`. Add `-- SESSION TAB` to start on one tab.

On a desktop with a status area (StatusNotifierItem), a globe there stands for
the app. Click it to open the window. Its menu shows how many sessions are
active and settled, lists each agent's open request for you, and has **Open
Browser** and **Quit Clast Browser**. Choose a request to watch its tab. The
globe turns into an orange exclamation mark while a request is open. Closing
the window then keeps the app running; starting it again shows its window.
This is tested with Waybar; KDE Plasma and GNOME's AppIndicator extension use
the same protocol but are not tested yet. Each new request also sends a desktop
notification, which opens the tab when clicked. Without a status area, closing
the window quits, and the window's list is where requests show. A window started
with `SESSION TAB` has no globe and quits when closed.

## Run on macOS

From the repository root, build the service and open the shell. Agents can use this
command to start it in the background without taking keyboard focus.

```sh
cargo build --locked --bin clast-browser && cargo run --locked --bin clast-browser-shell
```

Open `Clast Browser.app` to bring it to the foreground, or pass
`--activate` when launching the binary (`cargo run --locked --bin
clast-browser-shell -- --activate`).

Pass `--background` to start the shell with no window and no Dock icon; it
never becomes the active app. A globe item in the menu bar shows how many
sessions are active and settled, lists each agent's open request for you,
and has **Open Browser**, **Settings…** and **Quit Clast Browser**. Opening a window adds the
Dock icon. Closing the last window keeps the shell running in the menu bar;
quit it from the menu bar item or with **⌘Q**.

One shell runs per service. A second launch for the same service socket hands
its request to the running shell and exits. Without `--background` it opens a
window there when none is open, or shows the one an agent opened off screen,
and `--activate` brings the window forward.
For the socket `browser.sock`, the shell holds `browser.shell.lock` and
listens on `browser.shell.sock` beside it. A launch with
`CLAST_BROWSER_HOST_TOKEN` set reopens that workspace in its own shell.

When no service answers on its socket, the shell starts `clast-browser serve`
itself, on the same default socket and state directory the CLI and MCP server
use. It looks for `clast-browser` next to its own executable, then on `PATH`. The
first start downloads Chromium, so the window shows "Connecting" for a while.
The daemon logs to `browserd.log` in the state directory. It is a separate
process: it keeps serving agents after you quit the shell and stops Chromium
after its idle timeout. If a service is already running, the shell attaches
to it instead.

When the service ends under an open window, the window says so and tries again
after 1 second, then after ever longer waits of up to a minute. **Try again**
does it at once. A try starts the service as above when none answers. The
window then has a new workspace: it opens its own tabs again at their
addresses, and agents that had joined have to ask again. A server's tab that
you watch or control stays on show.

To use a custom socket or state directory, start the service in one terminal
and copy the state directory it prints.

```sh
shell_state=$(mktemp -d /tmp/clast-shell.XXXXXX)
printf '%s\n' "$shell_state"
cargo run --locked --bin clast-browser -- serve \
  --socket "$shell_state/browser.sock" --state-dir "$shell_state"
```

In a second terminal, from the repository root, substitute the printed path.

```sh
CLAST_BROWSER_STATE_DIR=/tmp/clast-shell.XXXXXX \
  cargo run --locked --bin clast-browser-shell
```

The tabs are listed in the sidebar; the header holds the active tab's
controls. Use **⌘T** or **+** for a new tab, **⌘L** to focus the address, and **⌘W** or the
tab's close button to close a tab. On an agent's tab, **⌘W** stops watching and
closes no tab. The close button shows on the active row and
on hover. Choose **View → Toggle Sidebar**, press **⌃⌘S** or click the sidebar
button to collapse the sidebar to a rail of tab initials. The shell saves that
choice as `shell-sidebar` in the state directory and restores it on the next
launch. Drag the expanded sidebar's right edge to resize it, between 160 and
420 points; the shell saves the width as `shell-sidebar-width` and restores
it on the next launch. Both limits are for an interface size of 100%, and the
sidebar always leaves the toolbar room. The window's size, position, screen and full screen state
are kept as `shell-window` and restored too. On a first start the window takes
70% of the screen's visible width and height, and at least 960 × 640 points.
If its screen is gone or smaller, it is moved and shrunk to be fully visible.
Only a window that opens in front returns to full screen. The sidebar's footer shows how many of the workspace's tabs are
loaded. The header's actions are icons; hover one for its name and shortcut.
Settings → Appearance sets the size of the browser's own controls, from 80%
to 150%. **⌃⌘+** and **⌃⌘−** step through the sizes and **⌃⌘0** goes back to
100%; the View menu has the same commands. Where the toolbar has little room,
the CPU gauge makes way for the address field: **⌥⌘U** and View → Resource
Usage open the details. Pages and macOS's own menus keep
their size. The shell saves the choice as `shell-interface-size` in the state
directory.
Type an HTTP or HTTPS URL and press Return.
A hostname without a scheme uses HTTPS. Click the page or press **⌘⇧L** to
return focus to the page. The window selects a neighboring tab when you
close the active tab. Quit with **⌘Q**. Stop a service you started in a
terminal with **Ctrl+C**; stop one the shell started with
`pkill -f 'clast-browser serve --socket'`. Quit the shell first: an open
window starts it again.

**Settings…** (**⌘,**, the app menu, the menu-bar item or the sidebar's gear) edits
`settings.toml` and `agent-cursor.json`. Under Service, **Start at login**
chooses what macOS starts when you log in:

- **Off**: nothing.
- **Service only**: the browser service, so agents can connect. There is no
  window or menu bar item until something opens the app, such as an agent
  that needs a WebKit tab. The service still stops when unused for the time
  set below, and an agent's next call starts it again.
- **Menu bar**: the shell with `--background`, which also starts the service.
- **Open window**: the shell with a window in front.

Each choice is a launch agent in the app, and the setting registers one of
them with macOS. macOS keeps which one, and may ask you to allow it under
System Settings → General → Login Items. The agent only starts the shell or
the service, so changing the setting leaves a running one open. The setting
works in `Clast Browser.app` only, since a build run from `target` has no
agents. Service settings the running service
only reads at start say so. While one waits, **Restart browser** stops the
service and starts it again, then reopens the window's tabs at their
addresses and shows the tab that was shown; each page loads afresh, so
unsaved form input is gone. Agent sessions refuse the restart
and are named; end them under Sessions first.

When an agent moves a pointer in the page, a glass cursor shows where it is,
when it presses and which element it acts in. It never takes your clicks and
goes away when you take the tab over. Its look is set in `agent-cursor.json`
in the state directory, which the shell re-reads when it changes
([docs/agent-cursor.md](../../docs/agent-cursor.md)).

To inspect a page, choose **View → Developer Tools** or press **⌥⌘I**. WebKit's
Web Inspector (Elements, Console, Sources, Network, Timelines, Storage and the
rest) docks below the page in the same window; its toolbar moves it to the
side or into its own window. The same command closes it. Each tab keeps its
inspector open across tab switches and sleep. This uses WebKit's private
`_WKInspector` API, as Tauri does, so this app cannot ship in the Mac App
Store. If a macOS release drops that API, the command falls back to Safari's
inspector, described next.

To inspect a page from Safari instead, choose **View → Allow Safari
Inspection**, then in Safari choose **Develop → Inspect Apps and Devices** and
pick the page. Safari shows the Develop menu once **Safari Settings → Advanced
→ Show features for web developers** is on. Each tab keeps its own setting
while you switch tabs; choose the menu item again to turn it off, which closes
an open Safari inspector.

To let an agent join the visible workspace, choose **File → Copy Workspace
Token** and pass that value as `CLAST_BROWSER_TOKEN` to the agent's CLI or MCP
process. Set its `CLAST_BROWSER_STATE_DIR` to the same directory as the
shell, or pass the daemon's socket as `CLAST_BROWSER_SOCKET`. The agent's
`tabs` command lists the shell's tabs, and its navigation and clicks run in
those same views.

The sidebar's **Browser sessions** section, closed until you open it (the
shell saves that as `shell-sessions`), lists the service's sessions, read every
5 seconds. **Active** rows show the session's avatar with its glyph, its agent label
or worktree, its tab count, an "idle" hint after 10 minutes without an agent
call and a "needs you" marker while it has an open request. **Settled** rows
say when an `mcp_auto` session ends, or that an explicit one is kept until you
end it, and have **Revive**. The close button ends a session: its row goes at
once and **Undo** stays for 10 seconds, until the service closes it. Hover a row
for a larger avatar and its agent, worktree, branch, pid (reported, verified or
mismatched), tabs and age. Avatars come from `crates/avatar` and show at 24 px
and larger; a session whose recipe the shell does not know shows its color and
glyph chip instead. While the section is open, the shell also reads `stats`: the card
lists each tab as unloaded, loaded, or with its JavaScript heap, and so does
each **Tab N** button's tooltip. A footer under the list shows the agent
browser's CPU and memory summed over its processes, such as
`CPU ≈6% · Memory ≈67 MB` (`No agent browser running` while none runs). Hover
the footer for the engine. All of these are estimates (≈): CPU is sampled over
1 s, memory is the physical footprint (Activity Monitor's "Memory"), and a
tab's heap is its renderer's, which other tabs can share. The rail hides the
section.

An active headless session has a **Tab 1**, **Tab 2**… button for each open
tab. Click one to watch that tab live in the page area, under a "Watching
<session> · Chromium" banner. It is the same tab, nothing is copied, and the
agent keeps working; the session does not settle while you watch. The view
follows the tab's navigations. **Stop watching**, choosing a window tab, opening
Settings, or the tab closing ends it. Frames come at `view.watch_fps` (default
5). A hosted session's tabs are already in its window and have no buttons.

While you watch a tab, the toolbar shows that tab's address, so you can check
the site before you type in it. The address is read-only, no tab of the window
is marked as selected, and Back, Reload and Take control, which act on the
window's own tab, are off. ⌘L stops watching and edits your own tab's address.

When an agent that names its project asks to use the browser, the prompt lets
you choose **Your window** or **Its own space** (macOS 14 or later): separate
tabs and logins, kept for that project
([A project's own space](../../docs/reference.md#a-projects-own-space)). What the
agent asked for is selected. A space stays in the Browser sessions section,
named after the project's directory, until you delete it. Its **Tab N** buttons
are there even when no agent uses it; click one to open the space in this app
and see the tab. The close button asks before it deletes the space with its
logins and tabs, and **Undo** still works for 10 seconds.

For a WebKit workspace the app hosts out of sight, watching mounts the live
tab in the page area and keeps its page state. A click in the page or a
keypress while it has focus takes the tab from the agents before your input
reaches it; ⌘ shortcuts and modifier keys alone do not. An agent's call
running in the tab finishes first; if it takes over 5 seconds, your input is
dropped and the banner says to try again. While you hold the tab, you can
scroll and the service refuses
agent changes. **Hand back** gives the agents control again. Switching tabs,
stopping the watch, or closing the window also hands back the tab.

Click in the watched frame to take the tab from the agent: its call in
flight finishes, then your click reaches the page where you clicked, mapped
from the scaled frame to the page. While you drive it, the agent's changes
of that tab are refused, the banner offers **Hand back**, and frames come
from Chromium's frame stream at `view.drive_fps` (default 60). Clicks and
double-clicks, scrolling, typed text, Return, Delete, Tab, the arrow keys,
Home, End, Page Up and Page Down reach the page. Scrolling only watches until a click has taken the tab.
Typing goes through the Mac's input method as in any text field, so dead
keys (^, ´ on a German layout) and input methods show what you compose in
the page until it is committed, with an input method's active segment
selected. ⌘A, ⌘Z, ⌘⇧Z and ⌘F reach the page, as do ⌘,
⌥ and ⇧ with those keys. ⌘C and ⌘X copy the page's
selection to the Mac clipboard (⌘X deletes it from a field), or what the
page's own `copy` or `cut` handler set, and ⌘V pastes
the clipboard's text; the clipboard is read or written only while you drive.
Keys go to the page after a click in the frame; a click anywhere else, a
window shortcut such as ⌘L, a ⌃ chord, Escape, or focus moving to another
view gives them back to the window. The shell reads your input with an event
monitor of its own window and posts no system events. **Hand back** returns the tab to the agent (it
needs a fresh snapshot) and the frames to the watch rate; stopping the watch
or closing the shell hands it back too. Driving another watched tab hands
the first back.

When an agent asks for you (`request_human`), the app posts one notification
per request, "<glyph> <session> needs you: <reason>", also while it runs from
the menu bar. It reads the sessions every 5 seconds for that, and asks for
notification permission at the first request. Clicking the notification
brings the browser forward with that tab: a headless tab opens in the watch
view, a tab of the window is selected, and a tab that is gone opens the
Browser sessions section instead. The notification goes away when the request
ends. When notifications are denied, or the app has no bundle id (a
development build run with `cargo run`), a banner with **Show** appears in the
window instead and the reason is printed to stderr.

Choose **Take control** (the hand in the toolbar) or a tab's context menu to pause
agent actions on that tab. A person icon marks tabs you hold in the sidebar.
Agents can still read those tabs. Choose **Hand back** to let agents act
again. They need a fresh snapshot before using element refs. Closing the
shell also releases the tabs you hold.

## Mac app

From the repository root, build `target/release/Clast Browser.app`:

```sh
scripts/mac-app.sh
```

When the build finishes, it asks whether to install the app in
`/Applications`, or to replace the copy already there. Say no to keep the
built app where it is and copy it yourself. `--install` installs without
asking, and `--no-install` only builds. Quit the app before replacing it. A
service still running from the previous build keeps serving until you stop it;
the script prints the command.

The script builds release binaries and renders the third-party notices with
`scripts/licenses.sh notices`. It puts the shell and `clast-browser` in
`Contents/MacOS` and copies `LICENSE`, `NOTICE` and `THIRD-PARTY-NOTICES.md`
into `Contents/Resources` before signing the bundle. Double-click the app
to open a window. It needs
no terminal and no environment variables. It uses the default state directory
(`~/.local/state/clast-browser`), so `clast-browser` and `clast-browser mcp`
reach its service with no variables set. Pass the token from **File → Copy
Workspace Token** to see the app's tabs. Quitting the app leaves the service
running, as above.

The script runs on Apple silicon Macs and builds an arm64 app for macOS 13 or
later, the minimum for the daemon's pinned Chromium. Raise `min_macos` in the
script when a Chromium update raises it. It always builds `aarch64-apple-darwin` into `target`, whatever
`CARGO_TARGET_DIR` or a Cargo `build.target` says. The app allows plain-HTTP pages in its web views
(`NSAllowsArbitraryLoadsInWebContent`). It has no icon yet. Its launch agents for Start at login are in
`Contents/Library/LaunchAgents`.

Ad-hoc signing is for local use: Gatekeeper blocks the app on other Macs. With
`CLAST_BROWSER_SIGN_IDENTITY` set to a Developer ID Application identity, the
script signs every executable with it, the hardened runtime and a timestamp
instead. The manual Release workflow builds, notarizes and publishes the app
that way ([docs/releases.md](../../docs/releases.md)). Building a universal
binary would also need the `x86_64-apple-darwin` target.

## Pick an element and send a note

1. Click **Annotate** (the pointer icon), then click an element on the page. Press Escape or
   click **Cancel pick** to exit the picker. If you switch tabs during a pick,
   the composer appears on the tab where you started.
2. Write a note and choose **Add** or press **⌘Return**. The picked
   element stays outlined while you write. The Notes panel shows the private
   note and its ID matches the badge on the page.
3. Choose **Send 1 from this tab** (the number counts the tab's private notes)
   when the notes are ready for an agent. Notes save in the
   workspace and wait there while the agent is disconnected. Use the same
   workspace token to see them after reopening the shell.
4. Read the answer and capture in the panel. Choose **Resolve** to clear its
   badge, or **Reply** to ask for another pass. **Reopen** on a resolved note
   returns the same request to the agent. **Element missing** means the
   shell could not find the element on the tab's current page.
5. Click a note to open it: the shell switches to its tab, scrolls to its
   element and outlines it until you click the note again. When the element is
   missing, the open note shows the capture taken when it was written.

**Annotate** works the same on an agent's headless tab that you watch, and the
Notes panel then shows the notes of that agent's workspace:

- From the first click on **Annotate** until you add or cancel the note, you
  control the tab: the agent can still read it, but its clicks, typing and
  navigation are refused. If you already control the tab, hand it back first.
- After you scroll the page, the editor moves to a strip above it, because the
  window no longer knows where the element is.
- If you stop watching with an unfinished note, or its page or session goes away,
  the window shows its text until you dismiss it, so you can copy it.
- **Copy for Agent** is off there: the tab already belongs to an agent.

It also works in your own Chromium tabs. Nobody else sees those notes until you
send them to an agent that has the tab, or choose **Copy for Agent** in the Notes
panel. They stay when you show another tab or stop sharing, and go when the last
Chromium tab that you annotated or shared closes, or the app quits. If an agent
has the tab, it waits while you annotate.
[When the service reaches a personal tab](../../docs/chromium.md#when-the-service-reaches-a-personal-tab)

## Native page acceptance

From the repository root in a logged-in macOS desktop session, agents can run these
suites without taking focus. The shell fixtures use an isolated
`clast-browserd`.

```sh
BROWSER_GATE_WAIT_SECONDS=2400 browser-gate run -- \
  cargo test --locked -p clast-browser-shell --test page_view
BROWSER_GATE_WAIT_SECONDS=2400 browser-gate run -- \
  cargo test --locked -p clast-browser-shell --test tab_sleep
BROWSER_GATE_WAIT_SECONDS=2400 browser-gate run -- \
  cargo test --locked -p clast-browser-engine-webkit --test native_fixtures
BROWSER_GATE_WAIT_SECONDS=2400 browser-gate run -- \
  cargo test --locked -p clast-browser-engine-webkit --test hidden_host
```

`hidden_host` runs its tabs unseen for 10 s. For the 10-minute soak, set
`CLAST_HIDDEN_SECONDS=600 CLAST_NATIVE_WINDOW_LIMIT_SECS=900`: a test that
keeps the desktop for more than 600 s is stopped.

The `sessions` suite runs the Browser sessions section against its own
service: the groups' counts, End with and without Undo, Revive, watching
a headless Chromium tab through a navigation, and driving it: a click and
keys sent through the app's own event dispatch type into the page, the
agent is refused meanwhile, and Hand back frees the tab. It also checks the
stats footer and hover card, and mounts and parks a live backstage WebKit
tab. With `CLAST_NATIVE_FOCUS_TESTS=1`, it verifies that the WebKit tab's
first click and buffered keys reach the page, that takeover blocks agent
changes, and that Hand back and Stop watching release control. It saves
`show-backstage-tab.png`, `sessions-section.png`,
`watch-headless-tab.png`, `watch-after-navigation.png`, `watch-driving.png`
and `sessions-stats.png` to `CLAST_SHELL_CAPTURE_DIR`. With focus tests
enabled, it also saves `show-backstage-tab-held.png`.

```sh
BROWSER_GATE_WAIT_SECONDS=2400 browser-gate run -- \
  cargo test --locked -p clast-browser-shell --test sessions
```

Leave `CLAST_NATIVE_FOCUS_TESTS` unset for agent runs. Each suite watches
workspace activation notifications and fails if its own process becomes
frontmost. For a hands-on check, set `CLAST_NATIVE_FOCUS_TESTS=1` to also run
the key-window and menu checks on an idle desktop.

The `menu_bar` suite checks that the first approved agent tab selects itself
in an ordered-out or minimized window without making the window key or
changing the frontmost app. Reconnecting under the same grant and opening
another tab leaves the window hidden. With `view.agent_open` at `notify` and
`none`, it denies and allows joins from the menu-bar menu and has the agent
click in its tab while no window is on screen.

The test launches the shell's GPUI window with no workspace token. A second
SDK client navigates and clicks in the visible tab, and the test checks the
DOM of the mounted WebKit view. With auto-allow off, a pairing client asks to join, the test
clicks **Allow**, and the grant reaches that same tab. Set
`CLAST_SHELL_CAPTURE_DIR` to save `join-prompt.png` before the click.
The harness enters two URLs in the address
bar, clicks Back and Forward, checks that Reload advances the page revision,
and stops a held response without showing an error. It also checks that a
native link click and a page's `history.pushState` update the shell chrome.
Other checks cover editing shortcuts, page focus after toolbar clicks,
resizing in points, the display's backing scale, tab state across switches,
per-tab Web Inspector access and its menu items, and focus restoration when
an agent wakes a sleeping tab.
The notes journey uses the picker button, cancels with Escape, and picks the
plain-text **Count: 0** heading to open the composer. It verifies that the
heading stays outlined while composing, the Notes panel narrows the WebKit
view, queuing shows a badge, and the page's counter button still works.
Opening the note from a scrolled page scrolls back and outlines the heading;
removing the heading then shows **Element missing** with the pinned capture
(`note-composing.png`, `note-opened.png` and `note-missing.png` with
`CLAST_SHELL_CAPTURE_DIR`).
Last, **⌃⌘S** collapses the sidebar and its button expands it, which widens and
narrows the page, and dragging the sidebar's edge narrows the page and back.
Set `CLAST_SHELL_CAPTURE_DIR` to a directory to save `sidebar-expanded.png`,
`sidebar-collapsed.png` and `sidebar-resized.png` of the window there.
An agent's claim on the active tab's notes then shows the bot badge in the
sidebar and the rail (`sidebar-claimed-expanded.png`,
`sidebar-claimed-collapsed.png`), and its release removes it.
If a higher-density display is connected, the test moves the window there
and verifies that the page keeps its logical dimensions.

## Real-keyboard IME check

1. Start the shell with `--activate` and the service as above. In a third terminal, from the repository root,
   run `python3 -m http.server 8765 --bind 127.0.0.1 --directory fixtures`.
2. Set the macOS input source to **Japanese – Romaji** in Hiragana mode.
   Refocus the shell, open a new tab, and paste
   `http://127.0.0.1:8765/counter.html?q=` into the address bar. If needed,
   press Right Arrow to place the caret at the end.
3. On the keyboard, type `nihon`. Confirm that marked `にほん` appears in
   the address field. Press Space and select `日本` from the candidates.
4. Press Return once. Confirm the marking disappears, the address field
   contains `日本`, and the tab still shows **New tab**. The fixture server
   should receive no request for this check yet.
5. Press Return again. Confirm that the server receives the URL with
   `q=%E6%97%A5%E6%9C%AC` and the tab title changes to **Counter**. The
   address bar should show the committed URL. Stop the fixture server and
   restore the previous input source.

Record which step failed and repeat from a fresh tab if a step fails.
A reproducible real-keyboard failure triggers the Tauri comparison from the
[shell UI stack spike](../../docs/shell-ui-stack-spike.md).

`cargo test -p clast-browser-shell --locked` also exercises SDK session
actions and events with the real daemon and Chromium. On macOS it sends
marked and committed text to the GPUI input handler in a test window. The
manual check covers the physical keyboard and AppKit's candidate window.

## GPUI dependencies

GPUI is not published by Zed. `gpui-pre` and `gpui-pre-platform` (`=0.3.12`)
are a crates.io snapshot of Zed commit
[`d2a4fb6`](https://github.com/zed-industries/zed/commit/d2a4fb6ded7c470be25d1541281da3882495b65b),
published by `huacnlee`, the maintainer of
[gpui-component](https://github.com/longbridge/gpui-component). The same
account publishes `gpui-component` and `gpui-kit-assets` (`=0.10.0`, from
gpui-component `f697c31`). These are the versions the shell UI stack spike measured.

To bump them, change all four pins together. Check that each new snapshot names
a Zed or gpui-component commit that exists upstream. Review the `Cargo.lock`
diff for new or moved packages, then rerun the shell tests and the manual IME
check on macOS.

Licences: `gpui-pre*`, `gpui-component` and `gpui-kit-assets` are Apache-2.0.
The bundled icons are Lucide (ISC, `LICENSE-LUCIDE` in `gpui-kit-assets`).
A distributed build must ship these notices. No licence or advisory check
covers this dependency tree yet.
