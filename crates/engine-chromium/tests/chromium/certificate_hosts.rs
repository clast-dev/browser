//! Self-signed certificates of chosen local hosts (#621), against real HTTPS
//! servers.

use std::time::Duration;

use clast_browser_engine::certificate_hosts::CertificateHostChange::{self, Add, List, Remove};
use clast_browser_engine::request_rules::RuleChange;
use clast_browser_engine::{Context, Engine, EngineError, NetworkRequest, TabId};
use clast_browser_engine_chromium::{
    Chromium, ChromiumContext, LaunchOptions, default_cache_dir, ensure_chrome,
};
use serde_json::{Value, json};

#[path = "../../../../tests/support/https.rs"]
mod https;

const REFUSED: &str = "net::ERR_CERT_AUTHORITY_INVALID";

async fn launched() -> Chromium {
    let exe = tokio::task::spawn_blocking(|| ensure_chrome(&default_cache_dir()))
        .await
        .unwrap()
        .unwrap();
    let opts = LaunchOptions {
        no_sandbox: std::env::var_os("CLAST_BROWSER_NO_SANDBOX").is_some_and(|v| v == "1"),
        adopt_popups: true,
        ..LaunchOptions::default()
    };
    Chromium::launch(&exe, &opts).await.unwrap()
}

async fn change(context: &ChromiumContext, change: CertificateHostChange) -> Vec<String> {
    let changed = context.change_certificate_hosts(change).await.unwrap();
    changed.unwrap().hosts
}

async fn refused(context: &ChromiumContext, tab: &TabId, url: &str) {
    match context.navigate(tab, url).await {
        Err(EngineError::NavigationFailed(why)) => assert!(why.contains(REFUSED), "{url}: {why}"),
        other => panic!("{url}: {other:?}"),
    }
}

async fn titled(context: &ChromiumContext, tab: &TabId, title: &str) {
    let shown = async {
        while context.tab_info(tab).await.unwrap().title != title {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let shown = tokio::time::timeout(Duration::from_secs(20), shown).await;
    shown.unwrap_or_else(|_| panic!("the title never was {title:?}"));
}

#[tokio::test]
async fn only_the_accepted_host_of_one_context_loads() {
    let (chromium, port, other_port) =
        (launched().await, https::serve().await, https::serve().await);
    let ours = format!("https://localhost:{port}/");
    let other = format!("https://127.0.0.1:{other_port}/");
    let context = chromium.create_context().await.unwrap();
    let neighbour = chromium.create_context().await.unwrap();
    let tab = context.open_tab(None).await.unwrap();
    let beside = neighbour.open_tab(None).await.unwrap();
    refused(&context, &tab, &ours).await;
    refused(&context, &tab, &other).await;

    assert_eq!(
        change(&context, Add("LOCALHOST".into())).await,
        ["localhost"]
    );
    // In a tab that was open and in a new one.
    context.navigate(&tab, &ours).await.unwrap();
    titled(&context, &tab, "Secure").await;
    let fresh = context.open_tab(Some(&ours)).await.unwrap();
    titled(&context, &fresh, "Secure").await;

    refused(&context, &tab, &other).await;
    refused(&context, &tab, &format!("{ours}to?{other}")).await;
    for (page, title) in [("frame", "Frame"), ("fetch", "blocked")] {
        let url = format!("{ours}{page}?{other}");
        context.navigate(&tab, &url).await.unwrap();
        titled(&context, &tab, title).await;
    }
    // The page can know that its fetch failed before the browser reports it.
    let ended = async {
        loop {
            let listed = context.network(&tab).await.unwrap().entries;
            let to_other = listed.into_iter().filter(|r| r.url == other);
            let failures: Vec<_> = to_other.map(|r| (r.resource_type, r.failure)).collect();
            if failures.iter().all(|(_, failure)| failure.is_some()) {
                break failures;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let failures = tokio::time::timeout(Duration::from_secs(20), ended).await;
    let failures = failures.expect("a request never ended");
    assert!(failures.iter().any(|(kind, _)| kind == "Fetch"));
    for (kind, failure) in failures {
        assert_eq!(failure.as_deref(), Some(REFUSED), "{kind}");
    }
    refused(&neighbour, &beside, &ours).await;

    for (given, why) in [
        ("*.localhost", "exact"),
        ("192.168.1.4", "not this machine"),
        ("0.0.0.0", "not this machine"),
    ] {
        let refusal = context.change_certificate_hosts(Add(given.into())).await;
        let refusal = refusal.unwrap().unwrap_err();
        assert!(refusal.contains(why), "{given}: {refusal}");
    }
    assert_eq!(change(&context, List).await, ["localhost"]);

    assert!(change(&context, Remove(None)).await.is_empty());
    refused(&context, &tab, &ours).await;
    refused(&context, &fresh, &ours).await;
    let later = chromium.create_context().await.unwrap();
    let tab = later.open_tab(None).await.unwrap();
    refused(&later, &tab, &ours).await;
}

/// A frame of another site has a renderer and a session of its own (#616).
#[tokio::test]
async fn a_frame_of_another_site_follows_the_accepted_hosts() {
    let (chromium, port) = (launched().await, https::serve().await);
    let context = chromium.create_context().await.unwrap();
    change(&context, Add("localhost".into())).await;
    change(&context, Add("127.0.0.1".into())).await;
    let tab = context.open_tab(None).await.unwrap();
    // The page is on one site, the frame that fetches on another.
    for (asked, said) in [("127.0.0.1", "allowed"), ("app.localhost", "blocked")] {
        let url = format!(
            "https://127.0.0.1:{port}/frame?https://localhost:{port}/fetch?https://{asked}:{port}/"
        );
        let want = format!("fetch {said}");
        let fetched = format!("https://{asked}:{port}/");
        let mut last = String::new();
        let shown = async {
            // Chromium drops a certificate check when a page or a frame
            // finishes loading meanwhile. The log then says to load again.
            'load: loop {
                let since = context.network(&tab).await.unwrap().entries.len();
                context.navigate(&tab, &url).await.unwrap();
                loop {
                    last = context.snapshot(&tab).await.unwrap().text;
                    let listed = context.network(&tab).await.unwrap().entries;
                    // The page can know that its fetch failed before the
                    // browser reports why.
                    let refused = |r: &NetworkRequest| {
                        r.url == fetched && r.failure.as_deref() == Some(REFUSED)
                    };
                    let ended = said == "allowed" || listed.iter().skip(since).any(refused);
                    if ended && last.contains(&want) {
                        return;
                    }
                    let dropped = |r: &NetworkRequest| {
                        (r.failure.as_ref()).is_some_and(|f| f.contains("load it again"))
                    };
                    if listed.iter().skip(since).any(dropped) {
                        continue 'load;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }
        };
        if tokio::time::timeout(Duration::from_secs(20), shown)
            .await
            .is_err()
        {
            let listed = context.network(&tab).await.unwrap().entries;
            panic!("{asked}: never {want:?} in {last}: {listed:#?}");
        }
    }
}

/// The browser process answers for a page that crashed: a change reaches the
/// tab, and so does the answer that its next page waits for.
#[tokio::test]
async fn a_crashed_tab_takes_a_change_and_loads_the_accepted_host() {
    let (chromium, port) = (launched().await, https::serve().await);
    let context = chromium.create_context().await.unwrap();
    let tab = context.open_tab(None).await.unwrap();
    let ours = format!("https://localhost:{port}/");
    let crash = async || {
        // The load of this address ends with the crash that it causes.
        context.navigate(&tab, "chrome://crash").await.unwrap_err();
        while !context.crashed(&tab).await.unwrap() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    crash().await;
    change(&context, Add("localhost".into())).await;
    assert!(context.crashed(&tab).await.unwrap());
    context.navigate(&tab, &ours).await.unwrap();
    titled(&context, &tab, "Secure").await;
    crash().await;
    assert!(change(&context, Remove(None)).await.is_empty());
    refused(&context, &tab, &ours).await;
}

/// Request rules (#617) hold a tab's requests before they connect: Chromium
/// still asks about the certificate, and a mocked response needs none.
#[tokio::test]
async fn a_tab_with_request_rules_follows_the_accepted_hosts() {
    let (chromium, port, other_port) =
        (launched().await, https::serve().await, https::serve().await);
    let ours = format!("https://localhost:{port}/");
    let other = format!("https://127.0.0.1:{other_port}/");
    let context = chromium.create_context().await.unwrap();
    change(&context, Add("localhost".into())).await;
    let tab = context.open_tab(None).await.unwrap();
    let rule = async |url: &str, action: Value| {
        let rule = serde_json::from_value(json!({ "url": url, "action": action }));
        let added = context.change_request_rules(&tab, RuleChange::Add(rule.unwrap()));
        added.await.unwrap().unwrap();
    };
    rule(&format!("{ours}never"), json!("block")).await;
    context.navigate(&tab, &ours).await.unwrap();
    titled(&context, &tab, "Secure").await;
    refused(&context, &tab, &other).await;
    let fetches = format!("{ours}fetch?{other}");
    context.navigate(&tab, &fetches).await.unwrap();
    titled(&context, &tab, "blocked").await;

    let headers = json!({ "access-control-allow-origin": "*" });
    let mock = json!({ "mock": { "status": 200, "headers": headers } });
    rule(&other, mock).await;
    context.navigate(&tab, &fetches).await.unwrap();
    titled(&context, &tab, "allowed").await;
}

/// Chromium shows no error page for a certificate it asked about: a reload
/// or a step through the history has only the failed request to end it.
#[tokio::test]
async fn a_reload_ends_when_its_certificate_is_refused() {
    let (chromium, port) = (launched().await, https::serve().await);
    let context = chromium.create_context().await.unwrap();
    change(&context, Add("localhost".into())).await;
    change(&context, Add("127.0.0.1".into())).await;
    let url = format!("https://127.0.0.1:{port}/");
    let tab = context.open_tab(Some(&url)).await.unwrap();
    context
        .navigate(&tab, &format!("https://localhost:{port}/"))
        .await
        .unwrap();
    let left = change(&context, Remove(Some("127.1".into()))).await;
    assert_eq!(left, ["localhost"]);
    let ends = Duration::from_secs(10);
    let back = tokio::time::timeout(ends, context.back(&tab)).await;
    let why = back
        .expect("the step back went on")
        .unwrap_err()
        .to_string();
    assert!(why.contains(REFUSED), "{why}");

    context.reload(&tab).await.unwrap();
    change(&context, Add("127.0.0.1".into())).await;
    change(&context, Remove(Some("localhost".into()))).await;
    let reload = tokio::time::timeout(ends, context.reload(&tab)).await;
    let why = reload.expect("the reload went on").unwrap_err().to_string();
    assert!(why.contains(REFUSED), "{why}");

    // Without any host Chromium shows its error page, which ends the reload.
    change(&context, Remove(None)).await;
    let reload = tokio::time::timeout(ends, context.reload(&tab)).await;
    reload.expect("the last reload went on").unwrap();
    assert_ne!(context.tab_info(&tab).await.unwrap().title, "Secure");
}

#[tokio::test]
async fn popups_and_restored_tabs_keep_the_accepted_hosts() {
    let (chromium, port) = (launched().await, https::serve().await);
    let ours = format!("https://localhost:{port}/");
    let context = chromium.create_context().await.unwrap();
    change(&context, Add("localhost".into())).await;
    let tab = context
        .open_tab(Some(&format!("{ours}link?{ours}")))
        .await
        .unwrap();
    let link = context.locate(&tab, "a").await.unwrap().unwrap().r#ref;
    context.click(&tab, &link).await.unwrap();
    let opened = async {
        loop {
            let tabs = context.list_tabs().await.unwrap();
            if let Some((popup, _)) = tabs.into_iter().find(|(id, _)| *id != tab) {
                return popup;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let popup = tokio::time::timeout(Duration::from_secs(20), opened).await;
    let popup = popup.expect("no popup opened");
    titled(&context, &popup, "Secure").await;
    context.close_tab(&popup).await.unwrap();

    context.navigate(&tab, &ours).await.unwrap();
    context.set_max_loaded_tabs(Some(1)).unwrap();
    let other = context.open_tab(None).await.unwrap();
    context.close_tab(&other).await.unwrap();
    context.reload(&tab).await.unwrap();
    titled(&context, &tab, "Secure").await;

    let carried = context.carry().await.unwrap();
    let replacement = chromium.create_context().await.unwrap();
    replacement.adopt_unloaded(carried).await.unwrap();
    assert_eq!(change(&replacement, List).await, ["localhost"]);
    replacement.reload(&tab).await.unwrap();
    titled(&replacement, &tab, "Secure").await;
}
