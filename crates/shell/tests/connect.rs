#![cfg(unix)]

use std::time::Duration;

use clast_browser_sdk::Endpoint;
use clast_browser_shell::{Session, SessionEvent};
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

#[tokio::test]
async fn visible_note_images_arrive_before_the_hidden_members_finish_loading() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("browser.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let endpoint = Endpoint {
        socket,
        state_dir: None,
        token: Some("test".into()),
        host_token: None,
    };
    let (release, held) = tokio::sync::oneshot::channel();
    let service = tokio::spawn(async move {
        let mut events = accept(&listener).await;
        reply(&mut events, "subscribe", json!({"kind":"done"})).await;
        let mut requests = accept(&listener).await;
        reply(&mut requests, "list_tabs", json!({"kind":"tabs","tabs":[]})).await;
        reply(
            &mut requests,
            "workspace_capabilities",
            json!({"kind":"workspace_capabilities","capabilities":["open"]}),
        )
        .await;
        reply(
            &mut requests,
            "usage",
            json!({"kind":"usage","loaded_tabs":0,"unloaded_tabs":0}),
        )
        .await;
        let notes: Vec<_> = ["n1", "n2", "n3"]
            .into_iter()
            .map(|id| json!({
                "note": id, "tab": "t1", "round": 1, "url": "https://example.test/",
                "revision": 1, "ref": "e1", "group": (id != "n3").then_some("n1"),
                "screenshot": true, "text": "Check the size", "status": "answered",
                "element": {"origin": "https://example.test", "nonce": "fixture", "text": "button"},
                "answer": {
                    "round": 1, "screenshot": true, "text": "Done",
                    "url": "https://example.test/", "revision": 2
                }
            }))
            .collect();
        reply(
            &mut requests,
            "note_list",
            json!({"kind":"notes","notes":notes}),
        )
        .await;
        let mut images = accept(&listener).await;
        let shot = json!({"kind":"screenshot","png_base64":"cG5n","revision":1});
        for expected in [
            ("n1", "pinned"),
            ("n1", "answer"),
            ("n3", "pinned"),
            ("n3", "answer"),
        ] {
            image_reply(&mut images, expected, &shot).await;
        }
        held.await.unwrap();
        for expected in [("n2", "pinned"), ("n2", "answer")] {
            image_reply(&mut images, expected, &shot).await;
        }
        // Keep the event connection open until the shell has both updates.
        let _ = events.get_mut().readable().await;
    });

    tokio::time::timeout(Duration::from_secs(5), async {
        let mut session = Session::connect(&endpoint).await.unwrap();
        assert!(matches!(
            session.recv().await.unwrap(),
            SessionEvent::NoteImagesChanged
        ));
        let frame = session.frame();
        for id in ["n1", "n3"] {
            assert!(frame.notes().pinned_capture(id).is_some());
            assert!(frame.notes().capture(id).is_some());
        }
        assert!(frame.notes().pinned_capture("n2").is_none());
        assert!(frame.notes().capture("n2").is_none());
        release.send(()).unwrap();
        assert!(matches!(
            session.recv().await.unwrap(),
            SessionEvent::NoteImagesChanged
        ));
        let frame = session.frame();
        assert!(frame.notes().pinned_capture("n2").is_some());
        assert!(frame.notes().capture("n2").is_some());
    })
    .await
    .expect("the visible images must arrive before the remaining requests are released");
    service.await.unwrap();
}

async fn reply(stream: &mut BufReader<UnixStream>, op: &str, reply: Value) {
    let request = receive(stream).await;
    assert_eq!(request["op"]["op"], op);
    send(
        stream,
        json!({"type":"response","id":request["id"],"result":{"ok":reply}}),
    )
    .await;
}

async fn image_reply(
    stream: &mut BufReader<UnixStream>,
    (note, image): (&str, &str),
    reply: &Value,
) {
    let request = receive(stream).await;
    assert_eq!(
        request["op"],
        json!({"op":"note_image","note":note,"image":image})
    );
    send(
        stream,
        json!({"type":"response","id":request["id"],"result":{"ok":reply}}),
    )
    .await;
}
