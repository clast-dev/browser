# Changelog

## 0.1.0 (unreleased)

The first public version. It was built from 2026-11-16 to 2026-11-27 before
this repository existed; its full history is in `git log`.

### Service

- One `clast-browser` command runs the service (`serve`), the MCP server
  (`mcp`) and the CLI. The old `clast-browserd` and `clast-browser-mcp` names
  still work for one release.
- The service, CLI and MCP server run on x86-64 Windows, built from source.
- The Linux archive holds the window, and `scripts/install.sh` adds it to
  the desktop menu.
- One process per machine owns one pinned `chrome-headless-shell`, with SHA-256
  checks, a signed updater, a staleness warning and pruning of old builds.
- Clients connect over a local socket with a token and get a workspace: a
  browser context with its own tabs and cookies. No client gets a raw CDP
  endpoint.
- New workspaces default to WebKit on macOS and Chromium on Linux and
  Windows, including headless sessions. Use `--engine chromium` to opt in to
  Chromium on macOS. If the Mac app cannot host WebKit, the call reports why.
- The service starts fast and loads Chromium only when needed. MCP and the CLI
  start it on demand, and launchd and systemd units can start it on the
  first connection. Idle tabs freeze after 60 s and stop using CPU, idle tabs
  unload, a tab that got input is spared, and engines sleep when no tab is
  loaded.
- `clast-browser bridge` carries one connection to the service over standard
  input and output, so that a client on another machine can reach it through
  `ssh` without an open port or a copied token. `RemoteEndpoint` in the SDK is
  that client: it lists, watches and drives the tabs of a server's agents.
- Settings live in `settings.toml` (`clast-browser config`).
- `--max-sessions` and `--max-memory` limit how many agent sessions run and
  the memory in use before no more start. A request past a limit fails at once
  or waits in line, first come first served.
- Every agent action is recorded in a local audit journal, with the label, text
  and test id of its target.
- Browsing history: each committed page, attributed to the person or to a
  session's agent, which only the owner token lists, searches, deletes and
  clears. Agent browsing is kept only with `history.record_agents = "on"`,
  and `history.retention` removes old entries.
- An attached app can answer the downloads and file pickers of Chromium and
  Firefox sessions, and of agents' WebKit sessions, through the SDK. Downloads need
  an open tab. With no app, both are refused and the
  agent gets a notice. macOS saves mark downloads for the first-open check
  on volumes that support quarantine. Agents list their downloads with
  `clast-browser downloads` or MCP's `downloads`, with the path of a saved
  file when the app shares it.
- The Mac app asks about the downloads and file pickers of your own Chromium
  tabs, the window's own WebKit tabs and the agent's session you watch.

### Agents (MCP, CLI, SDK)

- Navigation (back, forward, reload, stop) with a page revision, event
  subscription, tabs, scoped snapshots with refs, and screenshots of the page or
  an element.
- Input: click, keys, fill, select, paste, file upload, pointer and wheel input at
  element-local points, held across calls, plus answers to JavaScript dialogs.
- Workflows run many steps in one call, with secret parameters redacted as
  `[secret]`, refusal of ambiguous selectors, and action receipts.
- Evidence: console and network logs per tab (also in the Mac app's WebKit
  tabs), performance traces and video
  recording under `chromium.*`.
- `request` shows what one request sent and got back in Chromium and hosted
  WebKit: query, headers, submitted body, redirects and timing when available.
  Chromium also shows the initiating script. Traffic replies replace
  credentials with `[redacted]`.
- `network` filters by type and method and lists what came after an action or
  a cursor in Chromium and hosted WebKit.
  `network_messages` reads WebSocket and server-sent event messages (Chromium).
- `scripts` lists a page's scripts, searches them and reads part of one
  (Chromium), with credentials as `[redacted]`.
- `accessibility` finds images, controls, fields, links and frames without an
  accessible name, and says what it could not check (Chromium).
- `request_rules` mocks, blocks or changes the requests of one tab in a private
  test workspace (Chromium).
- `inspect` shows an element's HTML and the CSS selectors that find it, the most
  stable first, with their match counts (Chromium and WebKit).
- `site_brief` summarizes a Chromium or hosted WebKit session's pages,
  endpoint shapes and action-linked requests for one origin. The CLI can save
  the structural evidence as JSON. WebKit reports unavailable evidence in gaps.
- A smaller MCP tool set that costs agents less context. Sessions survive an
  MCP server restart and can be listed, ended and revived; each gets its own
  color and glyph.
- `request_human` asks the person for help. `clast-browser notes watch` and
  Claude Code channel events wake an agent when a note arrives.
- Another app can be the visible browser: `clast-browser app set` registers it,
  and `sdk::host::AppListener` takes the service's requests in it.

### Notes and the person in the loop

- People pin notes to elements with an engine-neutral picker. Agents claim a
  tab's notes and receive them over MCP. Notes find their element again by a
  DOM anchor, and notes on another page show as elsewhere, not missing.
- A person can take over a tab and hand it back, and see which agent holds a
  tab's notes.
- In a driven Chromium tab the person's drag reaches the page as one gesture
  (HTML5 drag and drop and pointer-captured handles included), the cursor
  follows the page (hand over a link, text cursor over a field), trackpad
  scrolling with momentum is forwarded, and frames are sharp on a Retina
  display. The cursor also follows links inside same-origin frames and open
  shadow roots, a move to a display of another density applies after the
  next gesture, and a hand back returns the tab to its own density with no
  stale 2x frame.
- In a driven Chromium tab a `<select>` opens a native menu in the Mac shell
  and the pick reaches the page, a color input opens the system color panel,
  and date and time fields take typed digits. Chromium's own popups for them
  would show in no frame. A `drive` with `popups: true` answers `popup`, and
  `choose` and `color` name the popup they pick for; without the flag popups
  open as before. Selects and date fields inside iframes are not covered.
- A mouse's back and forward buttons move the tab under the pointer through its
  history, in WebKit and Chromium tabs, personal and agent tabs alike. In an
  agent's tab they take it over, as a click does, unless there is no history
  that way. A `drive` takes `back` and `forward` for them.

### macOS app

- Find settings from the address bar or the Settings search field. Select
  a result to jump to its row, or toggle a switch that applies at once.
- Use address-bar prefixes to open a new Chromium or WebKit tab, or search
  only settings. Tab accepts an offered prefix as a chip.
- Add your own search engines in Settings → Search, make one the default, or
  search it with its keyword (`yt cats`). Sites that describe their search
  appear there too, unused until you enable them.
- Settings → Agent cursor previews the cursor on four sample pages, where it
  types, fills, clicks, moves and drags. Moving a slider shows what it changes.
- Add a server beside Browser sessions to see its agents' sessions, watch a
  tab there and take control of it, over your own SSH setup. When one of them
  needs you, the same alert comes as for an agent here, with the server's name.
  On Linux and Windows, Add server and Ctrl+N are on the list of sessions.
- `Clast Browser.app` (`scripts/mac-app.sh`): a dark GPUI shell with tabs in a
  resizable sidebar, live pages in hosted WebKit views, a docked Web Inspector,
  sleeping tabs behind a last-look screenshot, and a glass agent cursor.
- The agent cursor glides between targets, fades in and out instead of
  popping, jumps under Reduce Motion, and takes every timing from
  `agent-cursor.json` without a restart.
- Agents join the visible shell by approval; the default now needs no click.
  A host token controls who may join.
- Agents that share a window each get a color and glyph. The sidebar shows them
  on the tabs an agent opened or last acted in, and the journal names the agent
  of each event.
- Join approvals can last "this time" (until no connection has held the grant
  for 2 minutes, or 24 hours) or "always for this project", and MCP and the
  CLI report their working directory as the project. With
  `sessions.auto_allow_join` on, the default, agents also join a window on the
  person's profile and a project's own space without a prompt, for "this
  time". Changing the setting applies to the next join.
- An agent in a headless Chromium workspace, its project's own space or
  another WebKit workspace can ask for the person's sign-in to one site
  (`request_site_signin`). The profile host asks the
  person "this time", "always for this site" or "always for this project"
  and exports the site's cookies; the reply counts the cookies the workspace
  now holds. When the approval ends, the copied cookies are deleted again.
  An expiry over 400 days away is copied as Chromium's 400-day cap.
- The macOS app answers those requests as the profile host. Its window asks
  with the agent's workspace, the site and the project, and Manage Approved
  Agents lists the site sign-ins and revokes them. With no window open, a
  request waits for one and times out after 60 seconds.
- MCP agents ask with the `request_site_signin` tool and shells with
  `clast-browser request-site-signin SITE`; both report their working
  directory as the project and say what to do when the request fails.
- An agent joined to a profile window can fill a saved login into a password
  field (`fill_login{tab, ref}`) without the password reaching the service:
  the host binds the field, origin and document revision, the profile host
  asks the person (this time, always for this site or project, and which
  login when several are saved), and the host fills the password it keeps.
  The reply, journal, events and snapshots show `[secret]`; a page that
  navigated or replaced the field meanwhile answers `stale_ref`. The Mac
  app's profile windows fill from the Keychain and prompt as the profile
  host; Manage Approved Agents lists and revokes the approvals. WebKit
  snapshots show every password field's value as `[secret]`, also once the
  page shows it as text.
- `fill_login` also takes a username or email field (autocomplete `username`
  or `email`, `type=email`, a text or tel input in a form with a password
  field, or one named like `user|login|email|account|identifier`; a search
  box is refused) and fills only the username of the login the person picks.
  The reply and the prompt name the field: a username fill returns the
  username as `value`, and the app says the password follows on the next
  page. The service
  remembers that pick per grant and site while the grant lives, so on an
  identifier-first sign-in the password page fills the same login with no
  second prompt, and a "this site" or "this project" approval no longer asks
  again with several saved logins while the remembered one is still saved.
  `login_bound`, `login_fill_requested` and `login_filled` gain an optional
  `field` (`password` or `username`, default `password`).
- MCP agents fill a saved login with the `fill_login` tool and shells with
  `clast-browser fill-login TAB REF`; both print who was filled and
  `[secret]`, and say what to do when it fails.
- An embedded view API lets other macOS apps host the same tabs.
- `--background` runs the shell from a menu-bar item with no window or Dock
  icon. Closing the last window returns it there, and a second launch hands
  its request to the running shell.
- **Settings…** (⌘, or the sidebar gear) edits `settings.toml` and the agent
  cursor. **Restart browser** applies settings that wait for a restart and
  reopens the window's tabs; agent sessions still using the browser refuse it
  and are named.
- When an agent asks for the person, the app posts one macOS notification per
  request, even from the menu bar. Clicking it brings the browser forward on
  that tab. Without notification permission, or in a development build, a
  banner in the window shows the request instead.
- Your windows share one browser profile: a cookie set in one window shows in
  the others and outlives the agents' workspaces. It needs macOS 14; Settings →
  Profile says so on older macOS.
- The button beside the sidebar gear checks for a newer build of the installed
  channel (nightly, alpha or release) and turns into **Update** when one is
  out. Settings → Updates shows the installed build, the last check and the
  newer release. A local build does not check. **Update** downloads the new
  app, checks its SHA-256, signature and version, and **Restart to update**
  replaces the app and opens it again.

### Benchmarks

- A memory bench compares one shared service with one browser per agent.
- A token bench measures tokens per completed task across tool modes.
