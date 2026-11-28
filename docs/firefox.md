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
  telemetry), which is ordinary configuration.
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
full-page and element screenshots; console and network logs. Every other
operation answers `unsupported`.

- Snapshots and ref actions run hosted WebKit's DOM projection
  (`crates/engine-webkit/src/page_dom.js`) in a BiDi sandbox, so it passes the
  same parity fixtures (`fixtures/parity/`) with no listed difference.
- Clicks and typed text are DOM events from that sandbox (`isTrusted` false),
  as on hosted WebKit. Key presses, and the Delete that empties a field in
  `fill`, are BiDi input actions, which pages see as trusted.
- Network events cover HTTP(S) pages. Firefox reports none for `file:` URLs.
- Each context is a BiDi user context: its own cookies and storage.
- A modal dialog (`alert`, `confirm`, `prompt`) is dismissed by Firefox's
  default prompt handler, so it never hangs a call. The engine does not
  report or answer dialogs (no `Dialogs` capability).
- Not handled yet: a `window.open` popup becomes its own browsing context that
  no tab lists, freed only when its context ends; and the pin has no update
  window or staleness warning like Chromium's (`release.rs`).
- The host reports what a tab did when its next call arrives (a new document,
  URL or title), not the moment it happens, and the engine has no history, so
  `can_go_back` and `can_go_forward` stay false.

## Bumping

Mozilla ships a release every four weeks. Bump the pin with each one:

1. Pick the version `LATEST_FIREFOX_VERSION` names in the index.
2. Read both targets' hashes from that release's `SHA256SUMS`, then update
   `FIREFOX_VERSION` and the hashes in `download.rs` and in this table
   together.
3. Run `cargo test --locked -p clast-browser-engine-firefox`. Its tests
   download the new build.
