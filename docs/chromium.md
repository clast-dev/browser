# Pinned Chromium

The service runs one pinned `chrome-headless-shell` build per target.
`crates/engine-chromium/src/download.rs` holds the version and
the hashes. This page records where they come from.

| Field   | Value                                                                                                                |
| ------- | -------------------------------------------------------------------------------------------------------------------- |
| Version | `157.0.8103.78` (Chrome for Testing, Stable channel on 2026-11-16)                                                   |
| Source  | `https://storage.googleapis.com/chrome-for-testing-public/<version>/<platform>/chrome-headless-shell-<platform>.zip` |
| Index   | `https://googlechromelabs.github.io/chrome-for-testing/last-known-good-versions-with-downloads.json`                 |

| Target        | Platform      | SHA-256 of the zip                                                 |
| ------------- | ------------- | ------------------------------------------------------------------ |
| Linux x86_64  | `linux64`     | `f90329720fb61e5a76da9b6b509b6ad12a484c9c5df0359403e935177c6d153a` |
| Linux aarch64 | `linux-arm64` | `912fbf877e53de34d7b3cca5104f3b95607d41bd35412ccc6cd2a599ff0c0dbf` |
| macOS arm64   | `mac-arm64`   | `17bf66d53c1b1104dcb641c5b331cd4ac5d200c778f5feed0934a0b92deaf8d6` |
| macOS x86_64  | `mac-x64`     | `f1a6a9561eaf1f409849538de663695d36d72fbf1ebca4d42e47c7b5f2a157f3` |
| Windows x86_64 | `win64`      | `2138c1583d25d6f3abec5269943b2f430207d87a539895aa9e90cc4697ec0e1f` |

Chrome for Testing publishes no checksums. The hashes above were computed
from the downloads on 2026-11-16 (Windows: 2026-12-21), and the service refuses a zip that does not
match them.

The download lands in `$XDG_CACHE_HOME/clast-browser` (else `~/.cache/clast-browser`) on Linux,
`~/Library/Caches/clast-browser` on macOS and
`%LOCALAPPDATA%\clast-browser\cache` on Windows. `--cache-dir` or
`CLAST_BROWSER_CACHE` overrides the location. `clast-browser serve --install`
downloads the build and prints the executable's path.

## Personal tabs on Mac

Choose **File → New Chromium Tab**, or **New Chromium Tab** from the arrow
beside **+** in the sidebar.
⌘T still opens WebKit. Each Chromium tab uses the same personal Chromium
profile in the window. It starts on demand and closes after the last tab.
Reopening Chromium restores persistent cookies and site storage from
`personal-chromium` in the app state directory. Open tabs, unsaved forms
and session cookies can be lost when the process exits.

The app renders Chromium frames and sends input directly to the engine.
The tab's viewport is the page area in points, at the display's pixels per
point. Both follow when you resize the window or move it to another display,
once no mouse button is down. Frames are at most 3840 pixels on their longer
side, so a larger page area is scaled up from that.
You can **Annotate** a page as in a WebKit tab. WebKit sign-ins, saved login
tools and the Web Inspector stay with WebKit. Use **Back to WebKit** to leave a
Chromium tab running. Close it with ⌘W. Personal Chromium tabs dismiss JavaScript dialogs automatically. A
confirmation or prompt gets Cancel, so sites that require OK may need WebKit.
The line above the page says so. It also says what else went wrong there: the
page crashed and needs **Reload**, or a click did not reach it. If an agent
has the tab, the line keeps saying so.

A page opens a tab only from a click or key press, one per input; Chromium
closes the others. The tab is in the sidebar at once, also while its server
takes long to answer, and other tabs keep working meanwhile.

### Downloads and file pickers

The line above the page asks before a download is saved. **Save** puts it in
your Downloads folder, under a new name if the name is taken. **Save As…**
opens the system's panel. **Don't Save** leaves no file. The download runs
while the question waits, in a private folder that is emptied afterwards.

- A page that asks for a file opens the system's panel. If the tab is not on
  show, or an agent's click asked, the line has **Choose File…** instead, and a
  mark on the tab's row says that it waits for you.
- The question stays when the page goes on to another one. A file picker ends
  with its page, and both end with the tab.
- A download you said yes to goes on when you close the tab, also the last
  one. Without another page to show it, a bar on the home screen says how it
  went. It stops when you close the window or quit the app.
- A download that waits for your answer leaves 2 GB of the disk free. With less
  than that it stops once it has more than 16 MB, and with less than 256 MB at
  once. The line says why. After **Save** it has no such limit.
- A tab can have four open questions. More are refused.
- An agent that has the tab cannot answer for you and is not told how you
  answered. It can upload files itself, which takes the question of that input
  away.
- A new tab that turns out to be a download only closes, and the tab whose
  page opened it asks.
- Choosing a folder is not supported yet. The page gets a cancel.

The window's own WebKit tabs ask the same way, in a bar above the page, with
two differences. Their download starts only once you answer, so an open
question takes no disk space, and a server that waits too long can end it.
Closing the window or restarting the browser service stops it. A WebKit tab
from **Open in Other Engine** cannot save or choose files yet.

While you watch an agent's Chromium tab, the line above the page asks for
every tab of that session, and says so when it is not the one you see. The
differences:

- An answer is due within two minutes. After that the page gets a no.
- When you stop watching, open questions get a no, unless another app answers
  for the session. A download you said yes to goes on, and the line above the
  next page you see tells you how it went.
- A question ends when its tab goes on to another page.
- A page that asks for a file opens the system's panel only after you took the
  tab with a click. When an agent's click asked, the agent can still upload a
  file itself, which takes the question away.
- A download that stops to leave room on the disk takes its question away
  without a word. The agent is told that it failed.
- The agent is told whether a download was saved or refused, and that you
  refused a file. It never learns the path.

While nobody watches and no other app answers for the session, its downloads
and file pickers are refused at once.

On Linux and Windows a card over the page asks instead of the line, in your own
tabs and in an agent's Chromium or Firefox tab that you watch. It does not yet
name the full disk when it stops a Chromium download. A dialog opens by
itself only for your own click in the tab you see. After you stopped watching,
the next agent's tab you watch tells you how the download went. It also goes on
when closing the window quits the app, but then nothing tells you: look in the
folder. For a tab on a server the window does not answer: its downloads and file
pickers are refused, unless another app there answers for the session.

An agent's WebKit tab that you watch asks the same way. Its download starts
only once you answer, and quitting the app stops it. While nobody answers, a
file that WebKit can show, such as a text file, opens as a page.

### When the service reaches a personal tab

The service knows none of these tabs until you right-click one in the
sidebar and choose **Copy for Agent**, or **Annotate** its page. The window then
opens a workspace for such tabs alone and passes the service's calls on to the
Chromium it already runs. The page does not reload or move, and it keeps its
size, its form input and its sign-ins.

- Annotating gives no agent access. Your notes stay on this Mac until you
  choose **Send** while an agent has the tab, or hand the tab over with **Copy
  for Agent** in the Notes panel. **Send** reaches every agent that has the
  tab, a code only the agent that claims it. A sent note
  that is still waiting says **No agent has this** once its agent lost the tab.
  **Copy for Agent** hands it over again. An agent that got the tab without it
  has it after **Send again** on its card, which reaches every agent that has
  the tab. A closed tab's notes move to **Other tabs**.
  All go once the last tab that you shared or annotated closes, or the app or
  the service quits.
- The agent that claims the code reaches this tab and the tabs its pages
  open from then on. Agents that joined the window do not see it.
- An agent loses the tab on **Stop Sharing**, when the tab closes, and when the
  app or the service quits. An unclaimed code runs out after ten minutes. The
  service then forgets the tab, unless it has notes.
- While an agent has the tab, the line above the page says so, and it answers
  the page's dialogs. **Take control** dismisses an open one. The menu of a tab
  that the shared one opened has **Take control** and **Stop Sharing** too. The
  agent waits while you annotate the tab.
- The agent cannot open tabs in your profile on its own or change the page's
  size. It can go to `http` and `https` addresses only, as you can from the
  address field, so files and Chromium's own settings pages stay out of reach.
- Two agents can have one tab: one through its own code, the other because its
  tab opened it. The tab's row shows both, and **Take control** pauses both.
- A tab in an isolated session cannot be shared or annotated.

The Chromium runtime can also run on Unix without the Mac window.
Linux Firefox workspaces remain headless, though a person can watch and
drive their tabs. A personal Firefox tab would need a desktop host and a
separate persistent profile.

## Bumping

1. Pick a Stable version from the index and download the five zips.
2. Run `sha256sum *.zip`, then update `CHROME_VERSION` and the hashes in
   `download.rs` and in this table together.
3. Update `CHROME_RELEASED_AT` to the day that version became Stable.
4. Check that `net/base/features.cc` of that version still defines
   `TcpPortRandomizationWin`, which `cdp.rs` turns off on Windows. Chromium
   ignores a name it does not know, so a renamed feature brings the failed
   connections back without an error.
5. Run `cargo test --locked`. The acceptance tests download the new build.

## Updates

The service needs a signed updater and an update window. Both live in
`crates/engine-chromium/src/release.rs`.

- **Update window.** Eight weeks (`UPDATE_WINDOW`), counted from the
  release's Stable date. Past it, every start prints a warning and still
  runs, so CI and offline use keep working. The window is a usability
  trade-off: a pinned build already misses Chrome's security respins
  between major releases. Without a trusted key, the warning suggests a
  newer `clast-browser` instead of `--update`.
- **Starting never touches the network** once a build is installed. The
  daemon uses the newest build it has a verified manifest for, else the
  pinned one above.
- **`clast-browser serve --update MANIFEST-URL`** fetches the manifest and
  `MANIFEST-URL.sig`. It accepts the manifest only when the signature
  verifies against a key in `RELEASE_KEYS` and the version is newer than the
  current one. It installs the zip only when its SHA-256 matches the
  manifest, then records the signed manifest in the cache, one file per
  platform (`release-<platform>.signed`), so targets sharing a cache keep
  separate records. Each start verifies that copy again and falls back to
  the pinned build, with a warning, when it does not verify. It also uses
  the pinned build when the recorded release's build is missing. Concurrent
  updates on one cache take turns (`update.lock`).
- **Pruning.** After each `--update`, this platform's builds other than the
  pinned one and the current one are removed from the cache. A running
  daemon holds a shared lock on its build (`<build-dir>.lock`) for its
  whole run, also when `--chrome` names an executable inside the cache.
  Pruning skips a build whose lock it cannot take; a later `--update`
  retries it. Lock files are kept, since a process may already have one
  open. Only directories unpacked the way the installer lays them out are
  removed, and other platforms' builds in a shared cache stay.
- **What the signature protects:** the download path. An installed build
  is trusted as unpacked: whoever can write the cache directory already
  runs code as this user, so hashing the unpacked files on each start would
  add cost without protecting anything.

A manifest is JSON, signed with Ed25519 over its exact bytes. The `.sig` file
holds the 64-byte signature in base64:

```json
{
	"version": "158.0.8200.10",
	"released_at": 1797206400,
	"builds": {
		"linux64": {
			"url": "https://.../chrome-headless-shell-linux64.zip",
			"sha256": "<64 lowercase hex>"
		}
	}
}
```

**Not set up yet:** `RELEASE_KEYS` is empty, so every manifest is refused
and `--update` reports that this build trusts no release signing key. The
owner creates the key, keeps the private half outside the repository, and
adds the public half (32 raw bytes) to `RELEASE_KEYS`:

```sh
openssl genpkey -algorithm ed25519 -out release-key.pem
openssl pkey -in release-key.pem -pubout -outform DER | tail -c 32 | xxd -i
openssl pkeyutl -sign -rawin -inkey release-key.pem -in release.json | openssl base64 -A > release.json.sig
```

Add an offline backup key to `RELEASE_KEYS` alongside the live one. The
list is compiled in, so every daemon trusts a leaked key until it is
replaced by a `clast-browser` release without that key. Until then, a
manifest signed with the backup key replaces a bad release only when its
version compares newer than the bad one. Where manifests are published is
also still open.
