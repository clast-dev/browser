# Use the browser in your harness

There are three ways in. All of them talk to the `clast-browser` program, so
[install it](../README.md#try-it-headless) first.

| You want | Use |
| --- | --- |
| An agent that can browse | [MCP](#mcp) |
| Your own code that drives a page | [The Rust SDK](#rust) |
| Something that works beside an agent in its tabs, such as a bug reporter | [A feature](#a-feature) |

## MCP

`clast-browser mcp` is an MCP server on stdin and stdout. Start it as you start
any other stdio server; most harnesses take this shape:

```json
{
  "mcpServers": {
    "clast-browser": {
      "command": "clast-browser",
      "args": ["mcp", "--engine", "chromium"]
    }
  }
}
```

The first tool call starts the browser service, and the service keeps running
when your harness ends. Start one MCP server per agent session: each gets its own
workspace, with its own tabs and cookies. The
[MCP reference](reference.md#use-it-from-an-agent) has the engines, the
modes and the variables it reads.

## Rust

```toml
[dependencies]
clast-browser-sdk = "0.1"
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

It needs Rust 1.90 or newer.

Until the crates are on crates.io, depend on the repository instead:
`clast-browser-sdk = { git = "https://github.com/clast-dev/browser" }`.

[`examples/sdk-outside`](../examples/sdk-outside/src/main.rs) is a whole
program: it opens a page, reads it, clicks a button and takes a screenshot. The
steps are always the same:

1. `Endpoint::from_env()` finds the socket and the state directory.
2. `endpoint.ensure_service()` starts the service when none runs.
3. `endpoint.workspace_token()` makes a workspace. Keep the token to come back
   to its tabs.
4. `Client::connect(&endpoint.socket, &token)` connects to it.

The core opens, reads and controls tabs. Recordings, the console, workflows
and the rest are Cargo features, listed in the
[crate documentation](../crates/sdk/src/lib.rs).

### Choose the `clast-browser` it starts

By default the SDK starts the `clast-browser` beside your program, or else the
one on `PATH`. To choose another one, set `CLAST_BROWSERD` to its path, or pass
the path yourself:

```rust
use std::path::Path;

endpoint.ensure_service_with(Path::new("/opt/my-app/clast-browser")).await?;
```

Keep the file name `clast-browser` (`clast-browser.exe` on Windows) when you
bundle it. A file with another name is started like the old `clast-browserd`,
without the `serve` command, and never answers.

Use a `clast-browser` at least as new as the SDK. With an older one, a call it
does not know can end the connection.

A `clast-browser` that is missing, too old, cannot run on the machine or speaks
another protocol gives `Error::Binary`. Its message names the file and the
fix, so show it to your user. [How the service starts](reference.md#starting-the-service)
has the details.

## A feature

A feature is a program that joins an agent's workspace with its own grant. It
can ask the person to pick an element, draw badges and outlines, find an
element again after a reload, and take screenshots. It uses the same SDK.

[`examples/bug-reporter`](../examples/bug-reporter/src/main.rs) is a complete
one: the person clicks what is broken, a badge stays there across reloads, and
an agent reads the bug through the feature's own MCP server.

1. Get a grant. The person makes one in a terminal. The first column of the
   list is the session's id:

   ```sh
   clast-browser sessions list
   clast-browser sessions grant w2 "Bug reporter" --role feature    # prints the token
   ```

   Both need the same `CLAST_BROWSER_STATE_DIR` as your program, if it sets
   one. When the agent works in a visible Clast Browser window, your program
   can ask the person instead. After `ensure_service`, connect with
   `Client::pair(&endpoint.socket)`, which needs no token. Pick a workspace
   from `list_joinable`, call `request_feature_join` with its id, and use the
   `token` of the `JoinGrant` it returns.

2. Connect with that token: `Client::connect(&endpoint.socket, &token)`.
3. Turn on the Cargo features you need, such as `anchors` and `overlay`.
4. Listen for picks and page changes on a second connection with
   `Client::subscribe`.
5. Offer your own tools to the agent from your own MCP server.

The service removes a feature's drawing when its last connection ends. The
person can revoke the grant at any time.
[What each grant may do](reference.md#joining-by-approval) is in the reference.
