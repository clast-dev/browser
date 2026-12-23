use std::io::Cursor;

use clast_browser_sdk::{Capability, Client, ReceiptState, Tab, Viewport};

pub async fn pixels(client: &mut Client, tab: &Tab) -> (u32, u32) {
    let screenshot = client.screenshot(tab).await.unwrap();
    let decoder = png::Decoder::new(Cursor::new(screenshot.png));
    decoder.read_info().unwrap().info().size()
}

pub async fn exercise(client: &mut Client) {
    let caps = client.workspace_capabilities().await.unwrap().capabilities;
    assert!(caps.contains(&Capability::SetViewport));
    let tab = client.open_tab(None).await.unwrap();
    let other = client.open_tab(None).await.unwrap();
    let automatic = pixels(client, &tab).await;
    let other_size = pixels(client, &other).await;

    client.set_action("phone-viewport");
    client
        .set_viewport(&tab, Some(Viewport::new(393, 852, 3.0)))
        .await
        .unwrap();
    let receipt = client.automation().receipt("phone-viewport").await.unwrap();
    assert_eq!(receipt.state, ReceiptState::Done);
    assert_eq!(pixels(client, &tab).await, (1179, 2556));
    assert_eq!(pixels(client, &other).await, other_size);

    if let Some(multiplex) = client.multiplex() {
        multiplex.set_viewport(&tab, None).await.unwrap();
    } else {
        client.set_viewport(&tab, None).await.unwrap();
    }
    assert_eq!(pixels(client, &tab).await, automatic);
    assert_eq!(pixels(client, &other).await, other_size);
}
