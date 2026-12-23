//! Opens a page, reads it, clicks a button and takes a screenshot with the
//! SDK's default features, from a project outside the workspace (#535).
//! The service, the engine and the token come from `CLAST_BROWSER_*` (see
//! `Endpoint`). Like any agent, it leaves the service it started running.

use clast_browser_sdk::{Client, Endpoint};
use std::time::Duration;

const PAGE: &str = "data:text/html,<button onclick=\"out.textContent='Clicked'\">Go</button>\
                    <p id=out>Waiting</p>";

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let endpoint = Endpoint::from_env()?;
    endpoint.ensure_service().await?;
    let token = endpoint.workspace_token().await?;
    let mut ws = Client::connect(&endpoint.socket, &token).await?;

    let tab = ws.open_tab(Some(PAGE)).await?;
    let snapshot = ws.snapshot(&tab).await?.content.text;
    let button = ref_of(&snapshot, "button \"Go\"")
        .ok_or_else(|| format!("no Go button in the snapshot:\n{snapshot}"))?;
    ws.click(&tab, &button).await?;
    clicked(&mut ws, &tab).await?;

    let png = ws.screenshot(&tab).await?.png;
    if !png.starts_with(b"\x89PNG") {
        return Err("the screenshot is not a PNG".into());
    }
    ws.close_tab(&tab).await?;
    println!(
        "opened, read, clicked and took a {} byte screenshot",
        png.len()
    );
    Ok(())
}

/// Waits until the page shows the click's result.
async fn clicked(ws: &mut Client, tab: &clast_browser_sdk::Tab) -> Result<(), String> {
    let mut last = String::new();
    for _ in 0..20 {
        last = ws
            .snapshot(tab)
            .await
            .map_err(|e| e.to_string())?
            .content
            .text;
        if last.contains("Clicked") {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Err(format!("the click changed nothing:\n{last}"))
}

/// The ref on the first snapshot line that contains `needle`.
fn ref_of(snapshot: &str, needle: &str) -> Option<String> {
    let line = snapshot.lines().find(|l| l.contains(needle))?;
    let start = line.find("[ref=")? + "[ref=".len();
    line[start..].split(']').next().map(str::to_owned)
}
