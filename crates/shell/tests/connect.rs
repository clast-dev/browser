#![cfg(unix)]

use std::time::Duration;

use clast_browser_sdk::Endpoint;
use clast_browser_shell::Session;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};

async fn receive(stream: &mut BufReader<UnixStream>) -> Value {
    let mut line = String::new();
    assert_ne!(stream.read_line(&mut line).await.unwrap(), 0);
    serde_json::from_str(&line).unwrap()
}

async fn send(stream: &mut BufReader<UnixStream>, response: Value) {
    stream
        .get_mut()
        .write_all(format!("{response}\n").as_bytes())
        .await
        .unwrap();
}

async fn accept(listener: &UnixListener) -> BufReader<UnixStream> {
    let (stream, _) = listener.accept().await.unwrap();
    let mut stream = BufReader::new(stream);
    assert_eq!(receive(&mut stream).await["type"], "hello");
    send(
        &mut stream,
        json!({"type":"welcome","role":{"kind":"workspace","workspace":"test"}}),
    )
    .await;
    stream
}

#[tokio::test]
async fn connect_retries_the_crash_receipt_without_an_exit_event() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("browser.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let endpoint = Endpoint {
        socket,
        state_dir: None,
        token: Some("test".into()),
        host_token: None,
    };
    let service = tokio::spawn(async move {
        let mut events = accept(&listener).await;
        let sub = receive(&mut events).await;
        assert_eq!(sub["op"]["op"], "subscribe");
        send(
            &mut events,
            json!({"type":"response","id":sub["id"],"result":{"ok":{"kind":"done"}}}),
        )
        .await;
        let mut requests = accept(&listener).await;
        for result in [
            json!({"err":{"code":"browser_crashed","message":"browser exited"}}),
            json!({"ok":{"kind":"tabs","tabs":[]}}),
        ] {
            let request = receive(&mut requests).await;
            assert_eq!(request["op"]["op"], "list_tabs");
            send(
                &mut requests,
                json!({"type":"response","id":request["id"],"result":result}),
            )
            .await;
        }
        // Then which buttons the tabs have, and the usage in the sidebar's
        // footer.
        for (op, reply) in [
            (
                "workspace_capabilities",
                json!({"kind":"workspace_capabilities","capabilities":["open"]}),
            ),
            (
                "usage",
                json!({"kind":"usage","loaded_tabs":0,"unloaded_tabs":0}),
            ),
        ] {
            let request = receive(&mut requests).await;
            assert_eq!(request["op"]["op"], op);
            send(
                &mut requests,
                json!({"type":"response","id":request["id"],"result":{"ok":reply}}),
            )
            .await;
        }
    });

    let session = tokio::time::timeout(Duration::from_secs(5), Session::connect(&endpoint))
        .await
        .unwrap()
        .expect("the first crash receipt must not disconnect the shell");
    service.await.unwrap();
    assert!(session.frame().tabs().is_empty());
    assert_eq!(
        session.frame().browser_exit_message(),
        Some("The browser crashed. Open a new tab to continue.")
    );
}
