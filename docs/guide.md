# Clast Browser guide

Follow the [quickstart](../README.md) to connect an agent. The examples below
use a local page so you can try the browser without signing in to a site.

## Pin a note and review a fix

On the Mac app, open a page your coding agent can edit. For a first run, make
a disposable copy of the demo page. Run this from the repository root and
leave the server running. The [recording](captures/note-round-trip.mp4) runs
from picking the button to the answered note with both thumbnails.

```sh
demo_dir=$(mktemp -d)
cp fixtures/app-demo.html "$demo_dir/index.html"
printf 'Editable demo: %s/index.html\n' "$demo_dir"
python3 -m http.server 8766 --bind 127.0.0.1 --directory "$demo_dir"
```

1. In a fresh session with your connected agent, ask it to open
   `http://127.0.0.1:8766/` in a new Clast Browser tab and watch it
   for notes. Give the agent the printed file path so it knows which copy it
   can edit. With the installed skill, use
   `/clast-browser http://127.0.0.1:8766/` in Claude Code or
   `$clast-browser http://127.0.0.1:8766/` in Codex. If a join prompt
   appears, check that it names your agent and project before you allow it.
   An agent that waits with `clast-browser notes watch` can ask a second time
   for that command. **Your window** lets the agent use all of that window's
   tabs.
2. In that tab, click **Annotate** and select the pale **Join this walk**
   button. Write “Too faint to read. Make this button solid green.” and click
   **Add**. The note stays private until you click **Send 1 from this tab** in
   the Notes panel.

   ![The Notes panel with a private note on the pale button and the Send 1 from this tab button.](captures/note-ready.png)

3. The agent picks up the note, edits the file, reloads the tab, and answers.
   Open either thumbnail to see the before and after. Use **Divider** when
   the framing matches, or **Side by side** to inspect captures with
   different framing. If the element disappears, the answer can show a
   viewport capture.
4. Choose **Resolve** when the change looks right, or **Reply** to ask for
   another pass. **Reopen** on a resolved note sends the same request again.
   To show another element in your reply, click **Pick again**. To show an open
   menu or a hover, bring it up on the page first and press **⌥⌘P**.

Stop the server with Ctrl+C when you're done. See the [notes reference](reference.md#notes)
for note rounds, missing elements, and what the agent sees.

## Watch a tab and take control

In the Mac app, choose **Take control** on a shared tab to pause new agent
actions while you work on the page. Agents can still read it. Choose
**Hand back** to resume, and ask the agent to take a fresh snapshot before
its next action.

For a headless Chromium tab on the same service, open **Browser sessions**
in the sidebar and select the session's tab button to watch it live.
Click inside the watched page to take control, then choose **Hand back**
on the watch banner when you're done. An agent can also call `request_human`
to ask for your help on its tab. See [Watching a tab](reference.md#watching-a-tab) and
[Takeover](reference.md#takeover).

In the window on Linux and Windows, Ctrl+Alt+H takes control and hands it back.
While you watch, Tab goes through the window's buttons, such as **Take control**
and **Home**, and Enter presses one. While you have control, Tab goes to the
page. A tab you have control of keeps you until you hand it back: when you choose
another one, or Settings, the window offers to do both.

## Help an agent on a server

An agent on a machine without a screen can need you too. In the Mac app,
choose **+** beside **Browser sessions**. On Linux and Windows, choose **+**
beside **Agent sessions**, or press Ctrl+N in the list. Then type what you would
give to `ssh`: `devbox`, or `me@devbox`. While your computer is connected to
Tailscale, the form also lists the devices of that network, and ↓ and ↑ put
them into the field. The server's sessions then show under its name, below the
ones of this computer. Watch a tab, take control and hand it back as you do
here.

- An agent there that needs you alerts you as one here does, with the server's
  name, for as long as the app runs, also without a window. The alert opens
  its tab.
- The server needs `clast-browser`, and `ssh` has to reach it without asking
  for anything. The app uses your SSH configuration, and stores no password
  or key.
- The page stays on the server. Notes, recordings, downloads and your saved
  logins do not work in it.
- A server that does not answer says why. If `clast-browser` is not on the
  server's `PATH`, or the one there is too old, choose **Name its path…**.
- After a sign-in that is refused or that nobody answers, the app waits 30
  minutes before it tries again, so that a key's question does not come every
  minute. **Try again** or opening the list asks at once. If you sign in again
  with a tab you watch there, the list comes back by itself.
- **−** takes the server off the list. Its sessions go on.
- On Linux and Windows, Tab goes to the list, and the arrows go through the
  sessions, the servers and theirs. On a server, Enter folds its sessions,
  Delete takes it off the list, R tries again and P names its path.

[From another machine](reference.md#from-another-machine) has the details.

## Browse in tabs of your own on Linux and Windows

Choose **+** beside **Tabs**, press Ctrl+T, or type an address on the start page.
Your tabs run in Chromium, in a session of their own that no agent joins. The
sidebar lists them, and under them the agents' sessions with their tabs: choose
one to go there. Your tabs stay open meanwhile. In a narrow window the sidebar is
a row of icons, and the robot opens the agents' sessions.

| What you want to do | Where to start |
| --- | --- |
| Go somewhere | Type an address or a search, or pick a suggestion with the arrows and Enter or with the pointer. Once you have opened a tab, the start page lists the dev servers on this computer. |
| Search a site directly | Add a search engine and a keyword in **Settings → Search**, then type the keyword and the query. |
| Save a download or choose a file | A card at the top right of the page asks. **Save** puts the file in your Downloads folder, under a new name if the name is taken, and **Save As…** lets you choose where it goes. A page that asks for a file opens the system's dialog in the tab you see. For another tab, choose **Choose File…** on the card. |
| Answer such a card with the keyboard | Press F6: the keys go to the card. Tab goes through its buttons, Enter presses one, and F6 goes back. It works in an agent's tab, too. After **Save As…** or **Choose File…** the window ignores what you type until the system's dialog closes. If none comes up, press F6 or click elsewhere to go on typing there. |
| Use the keyboard | Ctrl+T and Ctrl+W open and close a tab, Ctrl+Tab and Ctrl+Shift+Tab switch. Ctrl+L goes to the address, Alt+Left and Alt+Right through the history, and F5 or Ctrl+R reloads. |
| Open a link in another tab | Ctrl+click or middle-click it: the tab waits behind the one you see. Shift+click or Ctrl+Shift+click shows it at once. |

Your tabs come back after you quit the app, and after the app, the service or
Chromium crashed or stopped. The sidebar lists them in their order, dimmed and
with a moon. They open again once you choose one, press Ctrl+T or go to an
address; before that nothing starts. Each loads its page when you first show it.
Ctrl+Tab goes to the one you saw last. A tab comes back with its address and
title only. Its history, what you typed into a form and where you had scrolled do
not come back. Neither does a blank tab, one whose address is longer than 8 KB,
or a download that still ran. What changed in the last second before a crash can
be missing, and a tab that its page closed by itself less than 10 seconds before
the end can come back.

What you signed in to stays: a site knows you again the next time you open it.
As in other browsers, a site that asks to be remembered only until the browser
closes forgets you. If Chromium itself is killed, the last half minute of that
can be lost.

The list of your tabs is in `your-tabs.json`, cookies and site data are in the
`your-tabs` folder, both in the
[state directory](reference.md#use-it-from-an-agent), `~/.local/state/clast-browser`
on Linux and `%LOCALAPPDATA%\clast-browser\state` on Windows. Only your account
can open them, and no agent's session uses them. Neither the list nor the
cookies are protected by a password. To sign out everywhere and clear this data,
quit the app and delete both once the browser is gone, usually after 10 seconds.
On Linux `pgrep -f your-tabs` prints nothing then. Windows says that a file is
in use until then: try again a moment later.

You cannot annotate the pages of your tabs or hand them to an agent yet.

An answer about a file is due within two minutes. After that the download is
not saved, or the page gets no file. A question ends when its page goes on to
another one, and a download you said yes to goes on when you close its tab.
Choosing a folder is not supported. On Linux the file dialog comes from
`xdg-desktop-portal`, which most desktops have. **Save** works without it.

## Find your way around the Mac app

| What you want to do | Where to start |
| --- | --- |
| Switch browser engines | Use **File → New WebKit Tab** or **File → New Chromium Tab** for a personal tab. Set defaults for personal tabs and new agent workspaces in **Settings → Tabs**. |
| Open a local dev server | The WebKit New Tab shows discovered loopback ports and Portless routes when available. You can also paste a local URL into the address bar. |
| Save a download or choose a file | A bar above the page asks where a WebKit tab's download goes. A page that asks for a file opens the system's panel. [Chromium tabs](chromium.md#downloads-and-file-pickers) and the tabs of an agent you watch ask in the line above the page. |
| Search a site directly | Add a search engine and a keyword in **Settings → Search**, then type the keyword and query into the address bar. |
| Inspect your WebKit page | Choose **View → Developer Tools** or press **⌥⌘I** for Web Inspector. |
| Show where an agent is clicking | Open **Settings → Agent cursor** to preview and tune the cursor. |
| Record a change on the page | On WebKit, pick an element and choose **Record element**. The recorder can also capture an element in watched Chromium. Save a QuickTime movie or an animated PNG. |

See the [Mac app reference](../crates/shell/README.md),
[cursor settings](agent-cursor.md), and [element recording instructions](reference.md#record-an-element).

## Give an agent a browser task

The agent can open pages, read an accessibility snapshot, inspect an element,
click or fill controls, and return screenshots. Snapshots give the agent
element references for the current tab. After a navigation or hand-back, it
should take a fresh snapshot.

Leave this running from the root of a checkout in another terminal. It needs
Python 3.

```sh
python3 -m http.server 8765 --bind 127.0.0.1 --directory fixtures
```

Then give the agent this task.

> Open http://127.0.0.1:8765/workflow.html in Clast Browser. Type Ada into
> **Name**, click **Save**, wait for **Saved Ada**, and show me a screenshot.

The [workflow reference](reference.md#workflows) shows the equivalent steps
as JSON. A workflow runs in one request, stops at the first required failure,
and returns evidence handles for its final snapshot and screenshot when
available. For a check you run regularly, the owner can save a sequence of
recorded actions and replay it from the CLI without an agent.
See [Saved workflows](reference.md#saved-workflows) and [Action receipts](reference.md#action-receipts).

## Diagnose what's happening on a page

| Question | What the agent can look at |
| --- | --- |
| What did the UI show? | Snapshot the tab and capture the viewport, full page, or an element where supported. |
| Did that action trigger an error? | Read the [console](reference.md#console) and [requests since the action](reference.md#requests-since-an-action). |
| What did the page send or receive? | Inspect [requests](reference.md#requests), response bodies, or [socket and event stream messages](reference.md#websocket-and-event-stream-messages), depending on the engine. |
| What API traffic and selectors did the browser observe for this site? | Ask for a [site brief](reference.md#site-brief). It summarizes retained evidence and reports gaps. |
| Is a Chromium page slow or visually broken? | Capture a [performance trace](reference.md#performance-traces) or a short [tab recording](reference.md#recordings). |

To try the console, ask the agent to open
`http://127.0.0.1:8765/evidence.html` with the fixture server running and
report the page's error and title. Expect `boom from evidence` in the
console and **Evidence done** in the tab.

## Choose what an agent can access

- **Headless workspace** keeps a separate browser session and starts signed
  out. Selecting `--engine chromium` in the MCP command gives a fresh agent
  session its own Chromium workspace. An existing token or resumed session
  takes precedence. [Engine selection](reference.md#use-it-from-an-agent)
- **Your window** lets the agent use the tabs in that shared Mac workspace.
  Joins are allowed automatically by default. Turn off auto-allow to review
  join requests and use **File → Manage Approved Agents** to revoke grants.
  The local OS account can access the service's owner token, so the join
  prompt governs sharing with agents and isn't an OS security boundary.
  [Joining by approval](reference.md#joining-by-approval)
- **One tab** hands a single tab to an agent that never joined your window.
  Right-click a tab in the Mac app's sidebar, WebKit or Chromium, and choose
  **Copy for Agent**, then paste into the agent. The text holds
  `/clast-browser claim <code>` and a sentence for agents without that command. The code works once, expires
  after 10 minutes, and copying again replaces an unused one. The agent
  sees and controls that tab and the tabs it opens from then on, never your
  other tabs. The tab keeps your sign-ins, so the agent could open another
  site there and act as you. Once the agent has claimed the code, the same
  menu shows **Stop Sharing**, which cuts it off at once; closing the tab or quitting the app ends it too.
  To hand over your notes on the tab as well, choose **Copy for Agent** in
  the Notes panel: from the arrow beside **Send**, or on the button itself
  while no agent that joined or claimed a tab is connected. The agent gets
  those notes with its claim, as they read then. Until then they stay
  private, also when nobody claims the code.
  [An agent in a shared tab](reference.md#an-agent-in-a-shared-tab)
- **Its own space** gives a project separate WebKit tabs and site storage on
  macOS 14 or later. Use it when you want a project to keep its own tabs and
  logins across sessions: start its agent with `CLAST_BROWSER_MODE=own-space`,
  or turn auto-allow off and pick it in the join prompt.
  [Project spaces](reference.md#a-projects-own-space)
- **Site sign-in** lets a supported headless workspace request cookies for
  one site from the Mac app. A joined agent can also ask to fill a saved
  login in a profile window. Review the site and approval scope before
  allowing either request. [Site sign-in](reference.md#site-sign-in-for-a-headless-workspace) ·
  [Saved login fill](reference.md#saved-login-fill-for-a-joined-agent)

Page captures and recordings can contain whatever is visible on the page.
Keep tokens private and review screenshots, replies, and logs before sharing
them. The service keeps [an owner-readable audit journal](reference.md#agent-audit-log)
of agent actions by default. See [how credentials are handled in replies](reference.md#credentials-in-replies)
for redaction limits.

## Preview limits

- The bundled Mac app is for Apple silicon and macOS 13 or later. Persistent
  project spaces and shared Mac profile storage require macOS 14 or later.
- Firefox runs headless [on Linux](firefox.md) and supports core navigation,
  forms, screenshots, console, and network. The Linux preview window can show
  a Firefox tab and take it over. Features such as dialogs and recording
  depend on the engine.
- Headless Chromium tabs can unload while idle. They reload on the next
  call that needs the page, which can lose transient state. Take a fresh
  snapshot when the service reports a reload. [Service behavior](reference.md#starting-the-service)
