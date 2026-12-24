//! What a client hears of a tab whose page crashed (#660).

use std::time::{Duration, Instant};

use clast_browser_sdk::{ErrorCode, Step};

use super::{Service, fixtures, processes, ref_of};

/// Kills the renderers of the service's browser.
fn kill_renderers(service: &Service) {
    let all = processes::all();
    let mut below = vec![service.child.id()];
    let mut next = 0;
    while let Some(&parent) = below.get(next) {
        below.extend(all.iter().filter(|p| p.ppid == parent).map(|p| p.pid));
        next += 1;
    }
    let renderer = |p: &&processes::Process| p.command.contains("--type=renderer");
    for p in all.iter().filter(renderer) {
        if below.contains(&p.pid) {
            processes::kill(p.pid);
        }
    }
}

#[tokio::test]
async fn a_crashed_tab_says_so_until_it_loads_a_page() {
    let (service, base) = (Service::start().await, fixtures().await);
    let mut ws = service.workspace().await;
    let url = format!("{base}/workflow.html");
    let tab = ws.open_tab(Some(&url)).await.unwrap();
    let button = ref_of(&ws.snapshot(&tab).await.unwrap().content.text, "button");
    assert!(!ws.tab_info(&tab).await.unwrap().crashed);

    kill_renderers(&service);
    let code = Some(ErrorCode::PageCrashed);
    tokio::time::timeout(Duration::from_secs(1), async {
        let snapshot = ws.snapshot(&tab).await.unwrap_err();
        assert_eq!(snapshot.code(), code, "{snapshot}");
        assert!(snapshot.to_string().contains("navigate"), "{snapshot}");
        let screenshot = ws.screenshot(&tab).await.unwrap_err();
        assert_eq!(screenshot.code(), code, "{screenshot}");
        let click = ws.click(&tab, &button).await.unwrap_err();
        assert_eq!(click.code(), code, "{click}");
        assert!(ws.tab_info(&tab).await.unwrap().crashed);
        assert!(ws.list_tabs().await.unwrap()[0].crashed);
    })
    .await
    .expect("a call on a crashed tab waits");

    let steps: Vec<Step> =
        serde_json::from_value(serde_json::json!([{ "step": "wait", "url": "/never" }])).unwrap();
    let started = Instant::now();
    let report = ws.automation().workflow(&tab, steps).await.unwrap();
    assert_eq!(report.failed.unwrap().error.code, ErrorCode::PageCrashed);
    assert!(started.elapsed() < Duration::from_secs(1));

    ws.navigate(&tab, &url).await.unwrap();
    assert!(!ws.tab_info(&tab).await.unwrap().crashed);
    assert!(!ws.list_tabs().await.unwrap()[0].crashed);
    ws.snapshot(&tab).await.unwrap();
}
