# Clast Browser

Watch your coding agent work in a live browser tab. Take control to try a
change yourself, then hand the tab back. Keep your own tabs open alongside
the agent's sessions.

**Early preview.** The desktop app runs on Linux, Windows and Apple silicon
Macs. Features vary by platform and engine. The CLI, MCP tools and SDK can
still change.

[Linux](#linux) · [Windows](#windows) · [Mac](#try-it-on-a-mac) ·
[Headless](#try-it-headless) · [Feature guide](docs/guide.md)

[Watch the 27-second demo](docs/captures/note-round-trip.mp4). Pin a note to
a button, send it to the agent and compare the original with the fix.

[![The Mac app with a demo page on the left. The Notes panel on the right shows a note asking for a solid green button, the original pale button beside the returned green one, and the agent's answer.](docs/captures/note-answered.png)](docs/captures/note-round-trip.mp4)

The Mac app after Claude Code changed the page and answered
([how it was captured](docs/captures/README.md)).

## Linux

On x86-64 Linux, the nightly installer adds **Clast Browser** to the desktop
menu and installs the CLI. The window needs Wayland and Vulkan.
Check the [Linux prerequisites](docs/releases.md#linux-prerequisites) first.

```sh
curl -fsSL https://raw.githubusercontent.com/clast-dev/browser/main/scripts/install.sh | bash -s -- nightly
~/.local/bin/clast-browser-shell
```

In **Settings → Agents → Agent apps**, choose **Connect** for Claude Code,
Codex or Antigravity. [Start a new session](#try-it-together).

## Windows

Look for `Clast-Browser-…-windows-x64-setup.exe` in the
[nightlies](https://github.com/clast-dev/browser/releases). The installer
is unsigned. [Check its checksum](docs/releases.md#windows-x64-setup), run
setup and open **Clast Browser** from Start. Older builds have no installer.

To connect Codex, run this in PowerShell. Setup leaves your `PATH` alone.

```powershell
$browser = "$env:LOCALAPPDATA\Programs\Clast Browser\clast-browser.exe"
codex mcp add clast-browser -- "$browser" mcp --engine chromium
```

If the download is missing, build both programs from a checkout with the
Rust MSVC toolchain. Use the full path to `target\debug\clast-browser.exe`
in the Codex command above.

```powershell
cargo build --locked --bin clast-browser --bin clast-browser-shell
.\target\debug\clast-browser-shell.exe
```

## Try it on a Mac

On Apple silicon with macOS 13 or later, the
[Homebrew cask](docs/releases.md#homebrew-on-apple-silicon) installs the
app and CLI. Nightlies have no Apple notarization. Expect Gatekeeper to
block first launch, even with Homebrew.

With Rust installed through rustup, you can build the app locally.

```sh
git clone https://github.com/clast-dev/browser
cd browser
scripts/mac-app.sh --no-install
open "target/release/Clast Browser.app"
```

In the app, open **Settings → Agent apps** and choose **Connect** for Claude
Code, Codex or Antigravity.

## Try it together

Start a fresh agent session with Clast Browser open. Give the agent your
local URL and ask it to open the page in Chromium and watch for notes.

1. On Linux and Windows, open **Agent sessions** and select the agent's
   tab. On Mac, check the project and agent before allowing a join request.
2. Choose **Annotate**, pick an element and add a note. Send it from the
   Notes panel when you're ready.
3. When the agent answers, click a thumbnail to compare the captures.
   Resolve the note or reply to ask for another change.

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

You can also use the [Bash installer](docs/releases.md#bash-on-linux) or
[run the Linux CLI with npm or npx](docs/releases.md#npm-and-npx-on-linux).

On a Mac, the app includes the command. Other systems can
[build it from source](docs/reference.md#quickstart).

With `clast-browser` on your `PATH` (Homebrew's `bin`, or `~/.local/bin` for
the script), run the command for your agent.

```sh
claude mcp add -s user clast-browser -- clast-browser mcp --engine chromium
codex mcp add clast-browser -- clast-browser mcp --engine chromium
agy mcp add clast-browser -- clast-browser mcp --engine chromium
```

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
- [Downloads, updates and removal](docs/releases.md) for all three platforms.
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
| `crates/shell` | [Desktop app](crates/shell/README.md) for macOS, Linux and Windows. |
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
