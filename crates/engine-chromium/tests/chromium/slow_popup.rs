//! #801: a page opens a tab whose server is slow to answer.

use std::time::Duration;

use clast_browser_engine::{Context, DriveInput, Engine, TabEvent, TabEventKind, TabId};
use clast_browser_engine_chromium::{Chromium, LaunchOptions, default_cache_dir, ensure_chrome};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::watch;

/// Chromium gets this long for the reply to a command.
const DEADLINE: Duration = Duration::from_millis(500);

/// Serves a page that is one link to `/late`, and that once `answer` is true.
/// Chromium asks for one address once at a time, so each click has its own.
async fn serve(answer: watch::Receiver<bool>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut answer = answer.clone();
            tokio::spawn(async move {
                let mut request = [0; 4096];
                let read = stream.read(&mut request).await.unwrap_or(0);
                let body = if request[..read].starts_with(b"GET /late?") {
                    let _ = answer.wait_for(|answers| *answers).await;
                    "<title>late</title><input type=password value=hunter2>"
                } else {
                    "<a href=/ onclick='this.href=`/late?${Math.random()}`' target=_blank \
                        style='position:fixed;inset:0'>open</a>"
                };
                let head = "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nConnection: close";
                let page = format!("{head}\r\nContent-Length: {}\r\n\r\n{body}", body.len());
                let _ = stream.write_all(page.as_bytes()).await;
            });
        }
    });
    origin
}

#[tokio::test]
async fn a_popup_is_a_tab_before_its_server_answers_and_works_after() {
    let exe = tokio::task::spawn_blocking(|| ensure_chrome(&default_cache_dir()))
        .await
        .unwrap()
        .unwrap();
    let opts = LaunchOptions {
        no_sandbox: std::env::var_os("CLAST_BROWSER_NO_SANDBOX").is_some_and(|v| v == "1"),
        adopt_popups: true,
        call_timeout: DEADLINE,
        ..LaunchOptions::default()
    };
    let chromium = Chromium::launch(&exe, &opts).await.unwrap();
    let context = chromium.create_context().await.unwrap();
    let (answer, waits) = watch::channel(false);
    let origin = serve(waits).await;
    let opener = context.open_tab(Some(&origin)).await.unwrap();
    let mut events = context.events().unwrap();
    let mut open = async || -> TabId {
        let click = DriveInput::Click {
            at: [40., 40.],
            count: 1,
        };
        context.drive(&opener, &click).await.unwrap();
        let opened = async {
            loop {
                if let TabEvent {
                    tab,
                    kind: TabEventKind::Opened,
                } = events.recv().await.unwrap()
                {
                    return tab;
                }
            }
        };
        let opened = tokio::time::timeout(Duration::from_secs(5), opened);
        opened.await.expect("a tab before the server answers")
    };
    let (stopped, late) = (open().await, open().await);
    tokio::time::sleep(DEADLINE * 3).await;
    let listed = context.list_tabs().await.unwrap();
    let listed: Vec<_> = listed.into_iter().map(|(tab, _)| tab).collect();
    assert_eq!(listed, [opener.clone(), stopped.clone(), late.clone()]);
    for tab in [&stopped, &late] {
        assert!(context.loading(tab).await.unwrap());
        let info = context.tab_info(tab).await.unwrap();
        assert_eq!(info.opener.as_ref(), Some(&opener));
    }

    context.stop(&stopped).await.unwrap();
    let ended = async {
        while context.loading(&stopped).await.unwrap() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let ended = tokio::time::timeout(Duration::from_secs(5), ended);
    ended.await.expect("the stopped tab loads no more");

    answer.send_replace(true);
    let shown = async {
        while context.tab_info(&late).await.unwrap().title != "late" {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let shown = tokio::time::timeout(Duration::from_secs(5), shown);
    shown.await.expect("the page shows once it came");
    let text = context.snapshot(&late).await.unwrap().text;
    assert!(
        text.contains("[secret]") && !text.contains("hunter2"),
        "{text}"
    );
}
