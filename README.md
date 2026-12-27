# Clast Browser

Clast Browser gives your coding agent a browser you can work in together.
Open your app, pin feedback to an element, and compare the agent's capture of
the fix with the original. Take control of the tab when you want to try
something yourself, then hand it back.

**Clast Browser is in early preview.** The desktop app runs on Apple silicon
Macs. Agents can also work in headless Chromium on Linux and macOS. Features
vary by engine, and the CLI, MCP tools, and SDK can still change.

Pin a note to a button, send it to your agent, then compare the original and
the updated button in the Notes panel.
[Watch the 27-second recording](docs/captures/note-round-trip.mp4).

[![The Mac app with a demo page on the left. The Notes panel on the right shows a note asking for a solid green button, the original pale button beside the returned green one, and the agent's answer.](docs/captures/note-answered.png)](docs/captures/note-round-trip.mp4)

The Mac app after Claude Code changed the page and answered
([how it was captured](docs/captures/README.md)).

## Try it on a Mac

Download a macOS arm64 build from the [nightlies](https://github.com/clast-dev/browser/releases)
and follow the release's opening instructions. You can also build the app
from source on Apple silicon with macOS 13 or later and Rust installed through
rustup.

```sh
git clone https://github.com/clast-dev/browser
cd browser
scripts/mac-app.sh --no-install
open "target/release/Clast Browser.app"
```

In the app, open **Settings → Agent apps** and choose **Connect** for Claude
Code, Codex, or Antigravity. Start a new agent session with the browser open.
Ask the agent to open your local app in Clast Browser and watch its tab for
notes. If a join prompt appears, choose **Your window** and allow the request.
Choose **Annotate**, pick an element and add a note, then send it from the
Notes panel. When the agent answers, open either thumbnail in the panel to
compare captures.
The [walkthrough](docs/guide.md#pin-a-note-and-review-a-fix) has a local page
you can use for a first try.

## Try it headless

On x86-64 Linux with glibc 2.34 or newer, such as Ubuntu 22.04, Debian 12 or
RHEL 9, install the newest build. A server also needs a few
[system packages and a sandbox step](docs/releases.md#linux-prerequisites).

With Homebrew, install the newest nightly from the
[clast-dev tap](https://github.com/clast-dev/homebrew-tap). Homebrew asks you
to trust a formula from a tap outside its own first.

```sh
brew trust --formula clast-dev/tap/clast-browser-nightly
brew install clast-dev/tap/clast-browser@nightly
```

Without Homebrew, the install script takes the newest release, or else the
newest alpha or nightly.

```sh
curl -fsSL https://raw.githubusercontent.com/clast-dev/browser/main/scripts/install.sh | bash
```

On a Mac, the app includes the command. Other systems can
[build it from source](docs/reference.md#quickstart).

With `clast-browser` on your `PATH` (Homebrew's `bin`, or `~/.local/bin` for
the script), run the command for your agent.

```sh
claude mcp add -s user clast-browser -- clast-browser mcp --engine chromium
codex mcp add clast-browser -- clast-browser mcp --engine chromium
agy mcp add clast-browser -- clast-browser mcp --engine chromium
```

If the script also installed the window, you can use **Settings → Agents →
Connect** there instead.

Start a fresh agent session and give it this first task.

> In Clast Browser, open https://example.com and tell me what the heading says.

Expect **Example Domain**. The first call that needs a page can report that Chromium
is still downloading. Retry once it finishes.

## Go further

- [Feature guide and examples](docs/guide.md) for notes, takeover, repeatable
  checks, debugging, and sharing access with an agent.
- [Use the browser in your harness](docs/embedding.md) with MCP or the Rust
  SDK, or write a feature that works beside an agent.
- [Technical reference](docs/reference.md) for the CLI, MCP, SDK, service
  configuration, and engine details.
- [Release assets and installation details](docs/releases.md) for the Mac app
  and the Linux x86-64 binary.
- [Contributing](CONTRIBUTING.md) and [private vulnerability reporting](SECURITY.md).

Licensed under [Apache-2.0](LICENSE). See [NOTICE](NOTICE) for attribution.

<details>
<summary>Crates</summary>

| Crate | Role |
| --- | --- |
| `crates/protocol` | Socket messages, authentication, and events. |
| `crates/os` | Local socket, private files and processes on Linux, macOS and Windows. |
| `crates/engine` | Portable engine trait and capabilities. |
| `crates/engine-fake` | In-memory engine for tests. |
| `crates/engine-chromium` | Pinned headless Chromium, private CDP transport, snapshots, and refs. |
| `crates/engine-firefox` | [Pinned Firefox on Linux](docs/firefox.md) over WebDriver BiDi. |
| `crates/engine-webkit` | Standalone macOS engine backed by WKWebView. |
| `crates/engine-hosted` | Forwards calls to the app that hosts a workspace. |
| `crates/view` | Hosts native page views and presents the active tab. |
| `crates/shell` | [Native macOS app](crates/shell/README.md). |
| `crates/kit` | Tabs, page input, address bar and saved logins for any browser UI, without its widgets. |
| `crates/cursor` | [Agent cursor](docs/agent-cursor.md) settings, motion, and rendering. |
| `crates/avatar` | Session avatars. |
| `crates/movie` | QuickTime movie writer for Chromium and the Mac app. |
| `crates/import` | Reads supported browser profiles for cookie and saved-login imports. |
| `crates/service` | Local socket, token grants, sessions, and browser workspaces. |
| `crates/sdk` | Protocol client used by the MCP server and CLI. |
| `crates/mcp` | MCP server on standard input and output. |
| `crates/cli` | The `clast-browser` binary for the CLI, MCP, and service. |

</details>
