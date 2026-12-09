use std::time::{Duration, Instant};

use clast_browser_sdk::{
    BriefGap, Client, ErrorCode, NetworkFilter, ScriptsQuery, SecretValue, Step, Tab, Target, Text,
    describe_request, new_action_id,
};

#[path = "../../../../tests/support/request_details.rs"]
mod request_fixture;
#[allow(
    dead_code,
    reason = "the Chromium contract also uses the peer and independent client"
)]
#[path = "../../../../tests/support/site_brief.rs"]
mod shop;

pub(super) async fn request_tab(agent: &mut Client) -> Tab {
    let url = request_fixture::api().await;
    let tab = agent.open_tab(Some(&url)).await.unwrap();
    agent.select_tab(&tab).await.unwrap();
    request_fixture::until_title(agent, &tab, "Sent").await;
    tab
}

pub(super) async fn check(agent: &mut Client, tab: &Tab) {
    use request_fixture::{assert_json, body, details, value};

    let d = details(agent, tab, "/api/json").await;
    assert_json(&d);
    let document = details(agent, tab, "/").await;
    assert_eq!(
        value(&document.steps[0].response_headers, "Set-Cookie"),
        Some("[redacted]")
    );
    let redirect = details(agent, tab, "/api/old").await;
    assert_eq!(redirect.steps.len(), 2);
    assert_eq!(redirect.steps[0].status, Some(302));
    assert_eq!(redirect.steps[1].status, Some(200));
    assert_eq!(
        value(&redirect.steps[0].response_headers, "Location"),
        Some("/api/new?token=[redacted]&page=3")
    );
    let long = details(agent, tab, "/api/long").await;
    let long_body = long.steps[0].body.as_ref().unwrap();
    assert_eq!(long_body.size, Some(70_000));
    assert!(long_body.truncated);
    assert_eq!(long_body.text.as_deref().map(str::len), Some(64 << 10));

    let filter = NetworkFilter::default();
    let log = agent.network(tab, filter).await.unwrap();
    let cursor = log.cursor.clone().unwrap();
    let all = format!(
        "{}{}{}{}{}",
        serde_json::to_string(&log).unwrap(),
        serde_json::to_string(&d).unwrap(),
        serde_json::to_string(&document).unwrap(),
        serde_json::to_string(&redirect).unwrap(),
        describe_request(&d)
    );
    for hidden in [
        "fixture-cookie-1",
        "fixture-cookie-2",
        "fixture-bearer-1",
        "fixture-query-key",
    ] {
        assert!(!all.contains(hidden), "{hidden} reached a WebKit reply");
    }

    let action = new_action_id();
    agent.set_action(&action);
    agent
        .workflow_with_secrets(
            tab,
            [
                Step::Fill {
                    target: Target::Selector("form [type=password]".into()),
                    text: Text::Plain("pä\"ss/ w&rd+1".into()),
                },
                Step::Fill {
                    target: Target::Selector("#note".into()),
                    text: Text::Secret("s".into()),
                },
                Step::Click {
                    target: Target::Selector("button[onclick]".into()),
                },
            ],
            [("s".into(), SecretValue(shop::SECRET.into()))].into(),
        )
        .await
        .unwrap();
    request_fixture::until_title(agent, tab, "Fields sent").await;
    let echo = details(agent, tab, "/api/echo").await;
    assert_eq!(value(&echo.steps[0].query, "w"), Some("[secret]"));
    assert_eq!(body(&echo.steps[0])["word"], "[secret]");
    assert_eq!(body(&echo.steps[0])["note"], "[secret]");
    for since in [&cursor, &action] {
        let log = agent
            .network(
                tab,
                NetworkFilter {
                    since: Some(since),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(log.requests.iter().any(|r| r.url.contains("/api/echo")));
        assert!(log.requests.iter().all(|r| !r.url.contains("/api/json")));
        assert!(!log.navigated);
    }

    let other = agent.open_tab(None).await.unwrap();
    let error = agent
        .network(
            &other,
            NetworkFilter {
                since: Some(&cursor),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::UnknownCursor));
    agent.close_tab(&other).await.unwrap();

    let shop = shop::Shop::start().await;
    agent.navigate(tab, &shop.url("/")).await.unwrap();
    agent.select_tab(tab).await.unwrap();
    let log = agent
        .network(
            tab,
            NetworkFilter {
                since: Some(&cursor),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(log.navigated);
    agent
        .workflow(
            tab,
            [Step::Click {
                target: Target::Selector("#search".into()),
            }],
        )
        .await
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let snapshot = agent.snapshot(tab).await.unwrap();
        if snapshot.content.text.contains("Search finished") {
            break;
        }
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let before = shop.request_count();
    let brief = agent.site_brief(tab).await.unwrap();
    assert_eq!(shop.request_count(), before);
    assert!(brief.untrusted);
    assert!(
        brief
            .endpoints
            .iter()
            .any(|e| e.path == "/api/search" && e.statuses == [200])
    );
    assert!(
        brief
            .endpoints
            .iter()
            .any(|e| e.path == "/api/graphql" && !e.request.is_empty())
    );
    assert_eq!(brief.gaps[&BriefGap::ScriptsUnsupported], 1);
    assert!(brief.gaps[&BriefGap::ResponseBodyUnavailable] > 0);
    let shown = serde_json::to_string(&brief).unwrap();
    assert!(!shown.contains(shop::COOKIE));
    assert!(!shown.contains(shop::BEARER));
    assert_eq!(
        agent
            .response_body(tab, &d.id, None)
            .await
            .unwrap_err()
            .code(),
        Some(ErrorCode::Unsupported)
    );
    assert_eq!(
        agent
            .scripts(tab, ScriptsQuery::default())
            .await
            .unwrap_err()
            .code(),
        Some(ErrorCode::Unsupported)
    );
    println!("ok mounted_webkit_reports_redacted_traffic_and_a_site_brief");
}
