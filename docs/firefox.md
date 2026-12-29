# Pinned Firefox

`crates/engine-firefox` runs one pinned, unmodified Firefox release per Linux
target, headless, over WebDriver BiDi. `crates/engine-firefox/src/download.rs`
holds the version and the hashes. This page records where they come from and
why we may use them.

The service starts this engine for a workspace created with
`create_workspace{engine: "firefox"}`: it runs `clast-browser firefox-host`,
which launches one Firefox, serves the workspace's calls as an ordinary
host ([view-hosting.md](view-hosting.md)) and ends with the workspace. An
agent's MCP server asks for one with `clast-browser mcp --engine firefox`
(or `CLAST_BROWSER_ENGINE=firefox`). See "Firefox workspaces" in the README.

| Field   | Value                                                                                                          |
| ------- | -------------------------------------------------------------------------------------------------------------- |
| Version | `161.0` (Firefox release, 2026-11-24)                                                                          |
| Source  | `https://archive.mozilla.org/pub/firefox/releases/<version>/<platform>/en-US/firefox-<version>.tar.xz`         |
| Hashes  | `https://archive.mozilla.org/pub/firefox/releases/<version>/SHA256SUMS`                                        |
| Index   | `https://product-details.mozilla.org/1.0/firefox_versions.json` (`LATEST_FIREFOX_VERSION`)                     |

| Target        | Platform        | SHA-256 of the tar.xz                                              |
| ------------- | --------------- | ------------------------------------------------------------------ |
| Linux x86_64  | `linux-x86_64`  | `3e9b1e5132d7b53b1ad968c7300281e90e6a0ef57d0656b1516202d686d25733` |
| Linux aarch64 | `linux-aarch64` | `b3c2992292efc4a2f7ab6abe2de0ba6e15a482d41813e469c255a2528cacf10a` |

The hashes are the ones Mozilla's `SHA256SUMS` lists for these files. A
download that does not match is refused. The build lands in the same cache
directory as Chromium ([chromium.md](chromium.md)), as
`firefox-<version>-<platform>/`.

The first workspace waits while its host downloads, verifies, and unpacks
Firefox. Concurrent first opens share the installed build. A download that
stops making progress fails with a Firefox download error after 30 seconds
of idle I/O. Once the build is ready, the host has 60 seconds to start and
attach. The service log records download, verification and unpacking, and
start-to-attach times.

macOS and Windows are out of scope: on macOS the visible shell hosts WebKit.

## Licensing

We may download and run the official build. Checked on 2026-11-28:

- **Code licence.** Firefox's source is under the
  [Mozilla Public License 2.0](https://www.mozilla.org/MPL/2.0/). Its
  obligations (sections 3.1 to 3.3) attach to distributing the software.
  Running it carries none.
- **We never distribute Firefox.** The user's machine downloads the build
  from Mozilla's own archive at run time, and nothing in this repository or
  its releases contains a Firefox binary. Puppeteer's `@puppeteer/browsers`
  installs Firefox the same way, from `archive.mozilla.org`.
- **Unmodified.** The build runs as Mozilla ships it. Only a fresh profile's
  `user.js` changes preferences (no first-run pages, update checks or
  telemetry, and a slow page keeps loading when the machine's network
  changes), which is ordinary configuration. The add-on that ends a download
  ([below](#downloads-and-file-pickers)) is our own, and Firefox runs it as it
  runs any temporary add-on.
- **Trademarks.** The
  [Mozilla trademark policy](https://www.mozilla.org/foundation/trademarks/policy/)
  allows naming the unmodified product. It does not allow Mozilla's marks in
  our product's name or logo. The engine is called `firefox` in the protocol
  and the docs as a plain statement of which browser runs. Keep "Firefox" out
  of product names, icons and branding.
- **Terms of use.** The
  [Firefox Terms of Use](https://www.mozilla.org/about/legal/terms/firefox/)
  and the [Acceptable Use Policy](https://www.mozilla.org/about/legal/acceptable-use/)
  do not restrict automated or test use. They forbid disrupting Mozilla's
  services. The engine downloads one file per version per machine and never
  polls Mozilla's servers.

## What it supports

Open, list and close tabs; navigate; snapshot (also of one element);
click, type, fill, press and choose a `<select>` option by ref; viewport,
full-page and element screenshots; console and network logs; page dialogs;
[downloads and file pickers](#downloads-and-file-pickers); a person's
[watch and takeover](#a-person-at-the-tab) and
[element pick](reference.md#element-picker), whose element a note or an anchor
finds again after a load. Every other operation answers `unsupported`.

- Snapshots and ref actions run hosted WebKit's DOM projection
  (`crates/engine-webkit/src/page_dom.js`) in a BiDi sandbox, so it passes the
  same parity fixtures (`fixtures/parity/`) with no listed difference.
- Clicks and typed text are DOM events from that sandbox (`isTrusted` false),
  as on hosted WebKit. Key presses, and the Delete that empties a field in
  `fill`, are BiDi input actions, which pages see as trusted.
- Firefox presses a button or a `<summary>` with Enter or Space, and a checkbox
  or radio button with Space, only in the tab that has the focus. A page hears
  of its focus only there, too. An agent's click, text or key gives it to its
  tab. While a person works in another tab of the workspace, that one keeps the
  focus, and the engine clicks the control itself (`isTrusted` false). Meanwhile
  a rich text editor that never had the focus takes no keys, and Enter and Space
  press nothing in a frame of another site. The focus is free again once an
  agent clicks, types or presses a key in the person's tab, or that tab is
  closed. A tab the agent opens takes it for a moment only.
- Network events cover HTTP(S) pages. Firefox reports none for `file:` URLs.
- Each context is a BiDi user context: its own cookies and storage.
- A page's `alert`, `confirm`, `prompt` or leave question stays open until
  the agent or the person answers it. The call that opened it answers
  `dialog_open` instead of waiting, and input and navigation are refused until
  the answer. Unlike in Chromium, snapshots and screenshots still work
  meanwhile.
- A workspace's tabs answer separately: a call on a page that never answers
  ends with `timeout` and holds up no tab of another site. Pages of one site
  can share a process, and then hang together. The calls of one tab run in the
  order they came, one at a time. Only a screenshot of the viewport, which
  the live view takes too, does not hold up the calls after it: it waits for
  every frame, and a frame of another site can be busy while the page around it
  takes input.
- Each tab, a popup too, is the only one of its own Firefox window, because
  Firefox sends the mouse to the tab in front of a window. So a page is always
  `visible`, also behind other tabs, until nobody uses it.
- A tab no call has used for the `--freeze-after` time (60 seconds) goes to
  rest: the host minimizes its window. The page then reports `hidden`, and its
  timers and animation frames run about once a second. It keeps its state and
  its size. Unlike a frozen Chromium page it still runs: its workers, requests
  and sound go on. The next call that needs the page restores the window first,
  which takes about a quarter of a second. Neither step moves the focus.
  A page at rest that opens a dialog stays hidden until that is answered. When a
  session begins to keep its tabs awake (`docs/reference.md`), the service asks
  for that every quarter of the `--freeze-after` time, so one at rest wakes a
  little later. A time under a second is too short to keep tabs awake reliably.
  Every window has the size of the headless screen without being maximized,
  since minimizing a maximized one would give its page another size.
- A popup a page opens (`window.open`, a `_blank` link) is a tab of the
  context it came from: it is listed after its opener, usable by later calls,
  and freed when closed or with the context. Through a workspace the host
  looks for new tabs when Firefox reports one, and for new and vanished tabs
  every 500 ms and after each click or key press. It announces a popup with the
  `opened` host event (id `p<n>`) and so the service emits `tab_opened`. Firefox
  reports an `originalOpener` for a popup, for `noopener` links too. It reports
  none for a Shift+click on a link that it opens itself (below): such a page is
  listed once every open under way in its context is answered, since a tab the
  engine opens has none either.
- A page opens a popup only from user input, and one per input: the profile
  turns Firefox's popup blocker back on, which its remote agent turns off.
  An agent's click or key press counts, and so does a person's pointer or key
  input at the tab, from the pointer press on. An agent's click gives the page
  the user activation a person's click does, once the element is found. Every
  popup is a tab, one that asks for a size too. It takes the focus for a moment,
  until the engine gave its window the size of the others and the focus back to
  the tab that had it. Firefox refuses the others without telling the
  service, so it sends no `popup_refused` event. The profile hides the bar
  Firefox would show for a refused one, which would resize the page. A person's
  click with Ctrl or Shift or the middle button opens a link the same way, and a
  link with a `referrerpolicy` of its own then sends no referrer. Firefox opens a
  link itself, with its policy, in a closed shadow root or in a sandbox without
  `allow-popups`.
- A link to another app (`mailto:`, `tel:`, `myapp:`) opens no app, and neither
  does a redirect to one. The page stays and takes further input, and the tab's
  `console` has a warning that names the link's scheme. The warning leaves out
  the rest of the address, since a sign-in can end at one with a secret in it.
  When the `sandbox` of a frame forbids the link, Firefox logs an error of its
  own, with the address. A link that opens in a new tab leaves that tab empty,
  with the warning. A person who watches the tab gets no message.
- Firefox does not follow a page's link to a `data:` address with HTML, SVG or
  plain text. The page stays, and about a second later the tab takes a person's
  input again and no longer says that it loads. The address opens when an agent
  or a person asks for it.
- A page whose process ends, as in a crash, leaves its tab: calls that need the
  page answer `page_crashed` and the tab says `crashed`, as for Chromium, until
  it loads a page. In the moment before Firefox reports the crash, a screenshot
  can show a blank page. Firefox's crash page takes no `data:` address, so the
  engine loads `about:blank` first, which stays in the tab's history.
- When only the process of a frame of another site ends, the page goes on. If
  Firefox gives a screenshot up over it, the engine waits half a second whether
  the page itself crashed, and then takes it once more.
- A pin past its update window warns: eight weeks, counted from the release
  date next to `FIREFOX_VERSION` in `download.rs` (Mozilla ships every four
  weeks, so two releases behind; Chromium's window is the same). Each start
  prints the warning to the service log and still runs. Bump `FIREFOX_RELEASED`
  with the version.
- The host reports a new document, a load and a dialog as they happen, but an
  address or title the page changes itself only when its next call arrives. The
  engine has no history, so `can_go_back` and `can_go_forward` stay false.

## A person at the tab

The owner can watch a Firefox tab and drive it as they drive a Chromium tab: the
service blocks the agent meanwhile and hands the same tab back. The person's
clicks, drags, wheel and keys are BiDi input actions, which pages see as
trusted, and they reach a frame of another site too. Menus and color pickers
are closed in the page, in its frames as well, and shown by the window. A press
waits for a page or frame that is busy, and is refused after 20 seconds: sent
earlier, it could open Firefox's own menu, which nobody sees and which takes
every later press. When the service takes the tab back with a button held, it
lets go of it without a click. That waits only for the page or frame the button
went down in: until it answers, the tab stays the person's. When a page begins
to hang just as a move is sent to it, and the person goes on to press a button
in another tab, that one move can land there. Going back loads the page again:
Firefox reports no
navigation for a page it restores from its back/forward cache, so the engine
turns that cache off.

What differs from Chromium:

- An input method's text reaches the page once it is committed. Until then the
  engine shows it at the field; the page gets no composition events.
- HTML5 drag and drop does not work: headless Firefox ends the drag as soon as
  it starts. Dragging with mouse events does.
- Firefox counts a double-click only within one BiDi call. The engine sends the
  `dblclick` event itself (`isTrusted` false) right after the second `click`,
  and both `click` events report a `detail` of 1. The word is selected before
  the `dblclick`, but after the handlers of `mouseup` and `click`. As in any
  browser, a page that prevents the `mousedown` gets no word selected, and one
  that prevents the `dblclick` does.
- Everything Firefox writes is in its profile, one folder in the service's
  temporary folder. That includes Firefox's own temporary files, such as an
  add-on it downloads. The profile goes with the workspace and when the service
  stops. After a `SIGKILL`, the next Firefox start removes it. A lock on the
  folder tells which profiles are in use, so containers on one machine can share
  a temporary folder. The lock does not reach another machine, or a second mount
  of a network folder.
- A page that cannot load shows Firefox's own error page.

## Downloads and file pickers

A page's download or file input asks the workspace's attached apps, as
[the reference](reference.md#downloads-and-file-pickers) describes. How the
engine does it:

- Firefox writes every download into the private profile while the question is
  open. A yes moves the whole file to its place. The profile goes with the
  workspace.
- BiDi can refuse downloads only before they begin. To end one after a no, the
  engine installs a small add-on of its own, which cancels that download, and
  removes it again. That takes about a tenth of a second. The add-on runs in no
  page and asks for the `downloads` permission only.
- Firefox closes the connection of a download that ended when the server sends
  the next bytes.
- Firefox dismisses each file picker at once and tells the page `cancel`. A
  script in each document keeps that event from the page until the app has
  answered, so a refusal is one `cancel` (`isTrusted` false). For this it wraps
  `HTMLElement.prototype.click` and `HTMLInputElement.prototype.showPicker`.
  Two kinds of input still hear the early `cancel`: one in a closed shadow
  root, and one outside the document that gets its click through
  `dispatchEvent`. A chosen file arrives there too, but Firefox may have thrown
  the second kind away by then when the page keeps no reference to it.
- A choice always replaces the files of the input, and the page hears `change`,
  also when an app chooses the same file again. Firefox by itself would take
  another file of the same name and size for the same one and keep the old.
- The questions leave out what the tab's password fields hold and held. When a
  document of the tab does not say that within half a second, the app sees only
  the origin of the download's address, and `download` as its name. When it is
  the document that asks, its origin is `null` in the question.
- While an unfinished download has the same name, Firefox numbers the next one,
  and the app sees `report(1).txt`.
- A PDF sent as an attachment is saved, not opened.

## Bumping

Mozilla ships a release every four weeks. Bump the pin with each one:

1. Pick the version `LATEST_FIREFOX_VERSION` names in the index.
2. Read both targets' hashes from that release's `SHA256SUMS`, then update
   `FIREFOX_VERSION`, `FIREFOX_RELEASED` and the hashes in `download.rs` and in this table
   together.
3. Run `cargo test --locked -p clast-browser-engine-firefox`. Its tests
   download the new build. Then run
   `cargo test --locked -p clast-browser-service --test firefox`, which also
   tests how downloads end and what a page hears of a file picker.
