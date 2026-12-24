//! #626: the accessibility check names each element without a name, passes
//! once it has one, and never calls a page it could not read clean.

use clast_browser_engine::{
    AccessibilityReport, AccessibilityRule as Rule, AccessibilitySkipReason as Reason, Context,
    Engine, InspectOptions, InspectTarget, MAX_ACCESSIBILITY_ITEMS, TabId,
};
use clast_browser_engine_chromium::{
    Chromium, ChromiumContext, LaunchOptions, default_cache_dir, ensure_chrome,
};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const FIXTURE: &str = include_str!("fixtures/accessibility.html");

/// `localhost` and `127.0.0.1` are different sites.
async fn serve() -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut request = [0; 4096];
                let read = stream.read(&mut request).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&request[..read]).into_owned();
                let body = match request.split(' ').nth(1).unwrap_or_default() {
                    "/" => FIXTURE.to_owned(),
                    "/cross" => format!(
                        "<title>Shop</title><button>Pay</button>\
                         <iframe title=Terms src='http://localhost:{port}/framed'></iframe>"
                    ),
                    "/framed" => "<img src='data:,'>".to_owned(),
                    "/canvas" => "<title>Chart</title><button>Zoom</button><canvas></canvas>\
                         <canvas aria-hidden=true></canvas><canvas hidden></canvas>"
                        .to_owned(),
                    "/hung" => format!(
                        "<title>Shop</title><button>Pay</button>\
                         <iframe title=Stuck src='http://localhost:{port}/loop'></iframe>"
                    ),
                    "/loop" => {
                        "<script>onload = () => setTimeout(() => { for (;;); })</script>".to_owned()
                    }
                    // None of these is a problem or hides one.
                    "/fine" => "<title>Fine</title><style>canvas { width: 9px }</style>\
                         <img alt='' title=T src=x><img alt='' tabindex=0 src=x>\
                         <svg width=9 height=9><path d='M0 8h9'/></svg>\
                         <div role=switch aria-label=Dark><img src=x></div>\
                         <button aria-label=Draw><canvas></canvas></button>\
                         <canvas role=none></canvas><div inert><canvas></canvas></div>\
                         <iframe aria-hidden=true role=img srcdoc='<button></button>'></iframe>\
                         <iframe title=Blank></iframe><div aria-hidden=true>"
                        .to_owned()
                        + &"<canvas></canvas>".repeat(600),
                    "/closed" => "<title>Closed</title><div id=host></div><script>\
                         host.attachShadow({ mode: 'closed' }).innerHTML =\
                         '<canvas></canvas><svg role=img width=9 height=9></svg>'</script>"
                        .to_owned(),
                    "/roles" => "<title>Roles</title>\
                         <iframe role=img title=Chart srcdoc='<button></button>'></iframe>\
                         <canvas role=IMG></canvas>"
                        .to_owned(),
                    "/failed" => {
                        "<title>Failed</title><iframe title=Gone src='http://127.0.0.1:1/'></iframe>"
                            .to_owned()
                    }
                    "/embeds" => "<title>Embeds</title><object data='data:text/html,x' width=9 \
                         height=9></object><object role=group data='data:text/html,x'></object>"
                        .to_owned(),
                    "/focus" => "<title>Focus</title><div role=button aria-label=Draw tabindex=0>\
                         <canvas tabindex=0></canvas><img tabindex=0 src=x></div>"
                        .to_owned(),
                    "/group" => "<title>Group</title><canvas role=group></canvas>\
                         <canvas role=button aria-label=Draw></canvas>\
                         <div role=listbox aria-label=Colors><canvas role=option></canvas>\
                         <div role=option><img src=x></div></div>"
                        .to_owned(),
                    // Controls that hide the properties of their form.
                    "/named" => "<title>Named</title><button></button><form>\
                         <input name=parentElement aria-label=a>\
                         <input name=getAttribute aria-label=b><canvas></canvas></form>"
                        .to_owned(),
                    "/many" => "<title>Many</title>".to_owned() + &"<button></button>".repeat(120),
                    _ => String::new(),
                };
                let reply = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(reply.as_bytes()).await;
            });
        }
    });
    port
}

async fn launch() -> (Chromium, ChromiumContext) {
    let exe = tokio::task::spawn_blocking(|| ensure_chrome(&default_cache_dir()))
        .await
        .unwrap()
        .unwrap();
    let opts = LaunchOptions {
        no_sandbox: std::env::var_os("CLAST_BROWSER_NO_SANDBOX").is_some_and(|v| v == "1"),
        // A frame that loops would stop the page around it too.
        isolate_sites: true,
        ..LaunchOptions::default()
    };
    let chromium = Chromium::launch(&exe, &opts).await.unwrap();
    let context = chromium.create_context().await.unwrap();
    (chromium, context)
}

/// The id of the element each finding's ref names, as `inspect` reads it.
async fn found(ctx: &ChromiumContext, tab: &TabId, report: &AccessibilityReport) -> Vec<String> {
    let options = InspectOptions {
        depth: 0,
        name: None,
    };
    let mut found = Vec::new();
    for finding in &report.findings {
        let element = match &finding.r#ref {
            None => "page".to_owned(),
            Some(r) => {
                let target = InspectTarget::Ref(r.clone());
                let tree = ctx
                    .inspect(tab, &target, &options)
                    .await
                    .unwrap()
                    .unwrap()
                    .tree;
                let id = tree.attributes.iter().find(|(name, _)| name == "id");
                id.map_or(tree.tag.clone(), |(_, id)| id.clone())
            }
        };
        found.push(format!("{} {element}", finding.rule.name()));
    }
    found
}

#[tokio::test]
async fn missing_names_are_found_with_a_ref_and_clear_once_repaired() {
    let (port, (_chromium, ctx)) = tokio::join!(serve(), launch());
    let tab = ctx
        .open_tab(Some(&format!("http://127.0.0.1:{port}/")))
        .await
        .unwrap();
    let report = ctx.check_accessibility(&tab).await.unwrap();
    assert_eq!(
        found(&ctx, &tab, &report).await,
        [
            "document_title page",
            "button_name pay",
            "field_label card",
            "field_label country",
            "field_label day",
            "field_label terms",
            "image_alt map",
            "link_name help",
            "item_name tab",
            "frame_title terms-frame",
            "button_name button",
        ]
    );
    assert!(report.complete, "{report:?}");
    assert_eq!(report.findings_omitted, 0);
    let sent = serde_json::to_string(&report).unwrap();
    for value in ["4111", "Ada", "hunter2", "Austria"] {
        assert!(!sent.contains(value), "{value} in {sent}");
    }

    let snapshot = ctx.snapshot(&tab).await.unwrap().text;
    let repair = snapshot
        .split_once("button \"Repair\" [ref=")
        .and_then(|(_, rest)| rest.split_once(']'))
        .unwrap()
        .0;
    ctx.click(&tab, repair).await.unwrap();
    let repaired = ctx.check_accessibility(&tab).await.unwrap();
    assert_eq!(repaired.findings, [], "{repaired:?}");
    assert!(repaired.complete);
    assert_eq!(repaired.checked, report.checked);
}

#[tokio::test]
async fn a_page_it_cannot_read_whole_is_incomplete_and_not_clean() {
    let (port, (_chromium, ctx)) = tokio::join!(serve(), launch());
    let open = async |path: &str| {
        let url = format!("http://127.0.0.1:{port}{path}");
        let tab = ctx.open_tab(Some(&url)).await.unwrap();
        let mut report = ctx.check_accessibility(&tab).await.unwrap();
        // Its frame loops some time after it has loaded.
        while path == "/hung" && report.complete {
            tokio::time::sleep(Duration::from_millis(100)).await;
            report = ctx.check_accessibility(&tab).await.unwrap();
        }
        (tab, report)
    };

    let (tab, cross) = open("/cross").await;
    assert!(cross.complete, "{cross:?}");
    assert_eq!(found(&ctx, &tab, &cross).await, ["image_alt img"]);
    assert!(cross.findings[0].in_frame);

    let (tab, fine) = open("/fine").await;
    assert_eq!(found(&ctx, &tab, &fine).await, [""; 0]);
    assert!(fine.complete, "{fine:?}");

    for (path, reason, problems) in [
        ("/canvas", Reason::Canvas, &[][..]),
        ("/hung", Reason::FrameUnread, &[]),
        ("/closed", Reason::Canvas, &["image_alt svg"]),
        ("/roles", Reason::FrameUnread, &["image_alt canvas"]),
        ("/failed", Reason::FrameUnread, &[]),
        ("/embeds", Reason::Embedded, &[]),
        ("/focus", Reason::Canvas, &["image_alt img"]),
        ("/group", Reason::Canvas, &["image_alt img"]),
        ("/named", Reason::Canvas, &["button_name button"]),
    ] {
        let (tab, report) = open(path).await;
        assert_eq!(found(&ctx, &tab, &report).await, problems, "{path}");
        assert!(!report.complete, "{path}: {report:?}");
        let reasons: Vec<_> = report.skipped.iter().map(|s| s.reason).collect();
        let parts = if ["/embeds", "/group"].contains(&path) {
            2
        } else {
            1
        };
        assert_eq!(reasons, vec![reason; parts], "{path}");
        assert!(report.skipped[0].r#ref.is_some(), "{path}");
    }

    let (_, many) = open("/many").await;
    assert_eq!(many.findings.len(), MAX_ACCESSIBILITY_ITEMS);
    assert_eq!(many.findings_omitted, 20);
    assert!(many.findings.iter().all(|f| f.rule == Rule::ButtonName));
}
