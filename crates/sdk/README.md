# clast-browser-sdk

Drive [Clast Browser](https://github.com/clast-dev/browser) from Rust: one
local browser service that your agents share, each with its own workspace.

The SDK talks to the `clast-browser` program, so
[install that first](https://github.com/clast-dev/browser#try-it-headless).

```rust,no_run
use clast_browser_sdk::{Client, Endpoint};

#[tokio::main]
async fn main() -> Result<(), clast_browser_sdk::Error> {
    let endpoint = Endpoint::from_env()?;
    endpoint.ensure_service().await?;
    let token = endpoint.workspace_token().await?;
    let mut ws = Client::connect(&endpoint.socket, &token).await?;
    let tab = ws.open_tab(Some("https://example.com")).await?;
    println!("{}", ws.snapshot(&tab).await?.content.marked());
    Ok(())
}
```

`ensure_service` starts the `clast-browser` beside your program, or else the
one on `PATH`, when no service runs.
Set `CLAST_BROWSERD` or call `ensure_service_with` to choose another one.

[Use the browser in your harness](https://github.com/clast-dev/browser/blob/main/docs/embedding.md)
covers MCP, the SDK and writing a feature. Everything beyond the core is a
Cargo feature, listed in the crate documentation. The API can change in any
0.x version.
