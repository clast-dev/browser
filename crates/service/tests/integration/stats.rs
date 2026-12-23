//! `stats`: the owner reads what the browser and each session cost; an
//! agent token cannot. Real Chromium figures are in `acceptance.rs`.

use clast_browser_engine::fake::{FAKE_TAB_HEAP, FakeEngine};
use clast_browser_sdk::{Client, ErrorCode};
use clast_browser_service::Service;

#[tokio::test]
async fn the_owner_reads_processes_sessions_and_tabs() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("browser.sock");
    let listener = clast_browser_os::local::Listener::bind(&socket).unwrap();
    let (service, owner) = Service::new(FakeEngine, dir.path().join("files"));
    tokio::spawn(service.serve(listener));
    let mut owner = Client::connect(&socket, &owner).await.unwrap();
    let busy = owner.create_workspace().await.unwrap();
    let idle = owner.create_workspace().await.unwrap();
    let mut agent = Client::connect(&socket, &busy.token).await.unwrap();
    agent.open_tab(None).await.unwrap();
    agent.open_tab(None).await.unwrap();

    let stats = owner.browser().stats().await.unwrap();
    let wire = serde_json::to_value(&stats).unwrap();
    assert_eq!(wire["service"]["pid"], std::process::id());
    assert!(wire["sessions"][0]["tabs"][0]["process_cost_unavailable"].is_string());
    let browser = stats.browser.expect("the fake browser runs");
    assert_eq!(browser.engine, "fake");
    let processes = browser.processes.unwrap();
    assert_eq!(processes[0].kind, "browser");
    assert_eq!(processes[0].cpu_percent, Some(2.5));

    let ids: Vec<_> = stats.sessions.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids, [busy.workspace.as_str(), idle.workspace.as_str()]);
    let tabs = stats.sessions[0].tabs.as_ref().unwrap();
    let names: Vec<_> = tabs.iter().map(|t| t.tab.as_str()).collect();
    assert_eq!(names, ["t1", "t2"]);
    assert!(tabs.iter().all(|t| t.loaded));
    assert_eq!(tabs[0].js_heap_used_bytes, Some(FAKE_TAB_HEAP));
    assert_eq!(
        stats.sessions[0].js_heap_used_bytes,
        Some(2 * FAKE_TAB_HEAP)
    );
    // A workspace that never reached the browser has no tabs to read.
    assert_eq!(stats.sessions[1].tabs.as_deref(), Some(&[][..]));
    assert_eq!(stats.sessions[1].js_heap_used_bytes, Some(0));

    // A loaded tab whose heap was not read leaves the total unknown
    // rather than understated.
    agent.open_tab(Some("https://noheap.test")).await.unwrap();
    let stats = owner.browser().stats().await.unwrap();
    assert_eq!(
        stats.sessions[0].tabs.as_ref().unwrap()[2].js_heap_used_bytes,
        None
    );
    assert_eq!(stats.sessions[0].js_heap_used_bytes, None);

    let refused = agent.browser().stats().await.unwrap_err().code().unwrap();
    assert_eq!(refused, ErrorCode::Forbidden);
}
