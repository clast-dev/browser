//! #617: who may add request rules, what is refused before any applies, and
//! what replies, the journal and a request's details show of one.

use clast_browser_sdk::{
    Client, ErrorCode, RequestRule, RuleKind, SecretValue, Step, Tab, WorkspaceEngine,
    WorkspaceOptions,
};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::{Service, journal_day_with_events, journaling_service};

const KEY: &str = "fixture-key-4711";

/// Serves a page that sends one request to `/save` and shows the status.
async fn serve() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let _ = stream.read(&mut [0; 8192]).await;
                let body = "<title>-</title><input id=q><script>\
                    fetch('/save', { method: 'POST', body: 'page' })\
                    .then((r) => document.title = r.status)</script>";
                let answer = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\ncontent-length: {}\r\n\
                     connection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(answer.as_bytes()).await;
            });
        }
    });
    base
}

fn rule(value: Value) -> RequestRule {
    serde_json::from_value(value).unwrap()
}

async fn agent(service: &Service, options: WorkspaceOptions) -> (Client, Client) {
    let owner = service.owner_token();
    let mut owner = Client::connect(&service.socket, &owner).await.unwrap();
    let grant = owner.create_workspace_on(options).await.unwrap();
    let agent = Client::connect(&service.socket, &grant.token).await;
    (owner, agent.unwrap())
}

async fn until_title(agent: &mut Client, tab: &Tab, title: &str) {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
    while agent.tab_info(tab).await.unwrap().title.text != title {
        assert!(
            tokio::time::Instant::now() < deadline,
            "never titled {title}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn only_a_private_test_workspace_takes_rules() {
    let (service, base) = (Service::start().await, serve().await);
    let chromium = || WorkspaceOptions::new(WorkspaceEngine::Chromium);
    let (_, mut personal) = agent(&service, chromium()).await;
    // Tab ids count from t1 in each workspace: this one is t2.
    personal.open_tab(None).await.unwrap();
    let tab = personal.open_tab(Some(&base)).await.unwrap();
    let block = rule(json!({ "url": "*", "action": "block" }));
    let refused = [
        personal.automation().add_request_rule(&tab, block).await,
        personal.automation().remove_request_rules(&tab, None).await,
        personal.automation().list_request_rules(&tab).await,
    ];
    for refused in refused {
        assert_eq!(refused.unwrap_err().code(), Some(ErrorCode::Forbidden));
    }
    personal.reload(&tab).await.unwrap();
    until_title(&mut personal, &tab, "200").await;

    // A bad rule is refused before it applies, and changes nothing.
    let (_, mut private) = agent(&service, chromium().private_test()).await;
    let own = private.open_tab(None).await.unwrap();
    for bad in [
        json!({ "url": "file:///etc/hosts", "action": "block" }),
        json!({ "url": "*", "action": { "mock": { "status": 200, "body": "x".repeat((256 << 10) + 1) } } }),
        json!({ "url": "*", "action": { "modify": { "set_headers": { "x": "1" } } } }),
        json!({ "url": base, "action": { "modify": { "set_headers": { "cookie": KEY } } } }),
    ] {
        let refused = private.automation().add_request_rule(&own, rule(bad)).await;
        let refused = refused.unwrap_err();
        assert_eq!(refused.code(), Some(ErrorCode::BadRequest), "{refused}");
        assert!(!refused.to_string().contains(KEY), "{refused}");
    }
    let unknown = private.automation().remove_request_rules(&own, Some("r1"));
    assert_eq!(
        unknown.await.unwrap_err().code(),
        Some(ErrorCode::BadRequest)
    );
    let none = private.automation().list_request_rules(&own).await.unwrap();
    assert!(none.rules.is_empty());

    // Nor does it reach another workspace's tab.
    let block = rule(json!({ "url": "*", "action": "block" }));
    let other = private.automation().add_request_rule(&tab, block).await;
    assert_eq!(other.unwrap_err().code(), Some(ErrorCode::UnknownTab));
}

#[tokio::test]
async fn no_reply_or_journal_shows_a_rules_credentials() {
    let (service, base) = (journaling_service().await, serve().await);
    let private = WorkspaceOptions::new(WorkspaceEngine::Chromium).private_test();
    let (mut owner, mut agent) = agent(&service, private).await;
    let tab = agent.open_tab(None).await.unwrap();
    let modify = rule(json!({
        "url": format!("{base}/save*"), "method": "POST",
        "action": { "modify": {
            "set_headers": { "authorization": format!("Bearer {KEY}"), "x-api-key": KEY },
            "body": format!(r#"{{"password":"{KEY}"}}"#),
        } }
    }));
    let mut shown = Vec::new();
    let added = agent.automation().add_request_rule(&tab, modify).await;
    shown.push(format!("{added:?}"));
    let query = json!({ "url": format!("{base}/x?api_key={KEY}"), "action": "block" });
    let added = agent.automation().add_request_rule(&tab, rule(query)).await;
    shown.push(format!("{added:?}"));

    agent.navigate(&tab, &base).await.unwrap();
    until_title(&mut agent, &tab, "200").await;
    let rules = agent.automation().list_request_rules(&tab).await.unwrap();
    let [_, modify] = &rules.rules[..] else {
        panic!("two rules: {rules:?}");
    };
    assert_eq!((modify.kind, modify.matched), (RuleKind::Modify, 1));
    assert_eq!(modify.set_headers, ["authorization", "x-api-key"]);
    shown.push(format!("{rules:?}"));
    let log = agent.inspect().network(&tab, Default::default()).await;
    let log = log.unwrap();
    let save = log.requests.iter().find(|r| r.url.ends_with("/save"));
    let id = save.unwrap().id.clone();
    let details = agent.inspect().request_details(&tab, &id, None).await;
    let details = format!("{:?}", details.unwrap());
    assert!(
        details.contains("x-api-key"),
        "the header it sent: {details}"
    );
    assert!(
        details.contains("\"page\""),
        "the body as the page gave it: {details}"
    );
    shown.push(details);

    // What a workflow typed as a secret is one in a rule's URL too.
    let typed = ["fixture typed 4711", "fixture-typed-4711"];
    let steps: Vec<Step> = serde_json::from_value(json!([
        { "step": "type", "selector": "#q", "secret": "typed" },
        { "step": "type", "selector": "#q", "secret": "name" }
    ]))
    .unwrap();
    let secrets = ["typed", "name"].into_iter().zip(typed);
    let secrets = secrets.map(|(name, value)| (name.to_owned(), SecretValue(value.into())));
    let secrets = secrets.collect();
    let ran = agent
        .automation()
        .workflow_with_secrets(&tab, steps, secrets);
    assert!(ran.await.unwrap().failed.is_none());
    let query = json!({ "url": format!("{base}/x?q=fixture+typed+4711"), "action": "block" });
    let added = agent.automation().add_request_rule(&tab, rule(query)).await;
    let added = format!("{:?}", added.unwrap());
    assert!(!added.contains("typed+4711"), "{added}");
    let named = json!({
        "url": format!("{base}/*"), "method": "fixture-typed-4711",
        "action": { "modify": { "remove_headers": ["fixture-typed-4711"] } }
    });
    let added = agent.automation().add_request_rule(&tab, rule(named)).await;
    let added = format!("{:?}", added.unwrap()).to_lowercase();
    assert!(!added.contains("fixture-typed-4711"), "{added}");

    // Four rules, a navigation and a workflow, after the tab's opening.
    let day = journal_day_with_events(&mut owner, 7).await;
    let events = owner.automation().journal_show(&day.session, None).await;
    let events = format!("{:?}", events.unwrap());
    assert!(events.contains("add_request_rule"), "{events}");
    shown.push(events);
    for shown in shown {
        assert!(!shown.contains(KEY), "{shown}");
    }
}
