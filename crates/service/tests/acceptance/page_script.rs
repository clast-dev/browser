use super::*;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};

async fn raw_script(service: &Service, token: &str, tab: &Tab) -> Value {
    let stream = clast_browser_os::local::Stream::connect(&service.socket)
        .await
        .unwrap();
    let mut wire = BufReader::new(stream);
    for (message, kind) in [
        (
            json!({"type": "hello", "protocol": clast_browser_protocol::PROTOCOL_VERSION, "token": token}),
            "welcome",
        ),
        (
            json!({"type": "request", "id": 1, "op": {
                "op": "run_page_script", "tab": tab.0, "source": "document.title = 'changed'"
            }}),
            "response",
        ),
    ] {
        wire.get_mut()
            .write_all(format!("{message}\n").as_bytes())
            .await
            .unwrap();
        let mut line = String::new();
        wire.read_line(&mut line).await.unwrap();
        let reply: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(reply["type"], kind);
        if kind == "response" {
            return reply["result"].clone();
        }
    }
    unreachable!()
}

#[tokio::test]
async fn page_script_raw_clients_need_the_private_agent_and_its_lease() {
    let service = Service::start().await;
    let mut owner = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let chromium = WorkspaceOptions::new(WorkspaceEngine::Chromium);
    let personal = owner.create_workspace_on(chromium).await.unwrap();
    let private = owner
        .create_workspace_on(chromium.private_test())
        .await
        .unwrap();
    let mut personal_host = Client::connect(&service.socket, &personal.host_token)
        .await
        .unwrap();
    let personal_tab = personal_host.open_tab(None).await.unwrap();
    let mut host = Client::connect(&service.socket, &private.host_token)
        .await
        .unwrap();
    let tab = host.open_tab(None).await.unwrap();
    let title = host.tab_info(&tab).await.unwrap().title.text;
    let personal_title = personal_host
        .tab_info(&personal_tab)
        .await
        .unwrap()
        .title
        .text;
    for (token, target) in [
        (&personal.token, &personal_tab),
        (&private.host_token, &tab),
    ] {
        let reply = raw_script(&service, token, target).await;
        assert_eq!(reply["err"]["code"], "forbidden", "{reply}");
    }
    host.browser().take_over(&tab).await.unwrap();
    let reply = raw_script(&service, &private.token, &tab).await;
    assert_eq!(reply["err"]["code"], "under_human_control", "{reply}");
    assert_eq!(host.tab_info(&tab).await.unwrap().title.text, title);
    assert_eq!(
        personal_host
            .tab_info(&personal_tab)
            .await
            .unwrap()
            .title
            .text,
        personal_title
    );
    host.browser().hand_back(&tab).await.unwrap();
    let reply = raw_script(&service, &private.token, &tab).await;
    assert_eq!(reply["ok"]["kind"], "page_script", "{reply}");
    assert_eq!(reply["ok"]["text"], "\"changed\"");
}

#[tokio::test]
async fn page_script_returns_marked_json_and_keeps_source_and_result_out_of_the_journal() {
    let service = journaling_service().await;
    let base = fixtures().await;
    let mut owner = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let grant = owner
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium).private_test())
        .await
        .unwrap();
    let mut agent = Client::connect(&service.socket, &grant.token)
        .await
        .unwrap();
    let url = format!("{base}/workflow.html");
    let tab = agent.open_tab(Some(&url)).await.unwrap();
    let other = agent.open_tab(Some(&url)).await.unwrap();
    assert!(
        agent
            .workspace_capabilities()
            .await
            .unwrap()
            .capabilities
            .contains(&clast_browser_sdk::Capability::RunPageScript)
    );
    let read = "document.querySelector('#who').value";
    let initial = agent
        .automation()
        .run_page_script(&other, read)
        .await
        .unwrap()
        .text;
    let multiplex = Client::connect_negotiated(&service.socket, &grant.token)
        .await
        .unwrap();
    assert_eq!(
        multiplex
            .multiplex()
            .unwrap()
            .run_page_script(&other, read)
            .await
            .unwrap()
            .text,
        initial,
    );
    let result = agent
        .automation().run_page_script(
            &tab,
            "/* fictional-source-marker */ document.querySelector('#who').value = ['Bramble', 'Vale'].join(' ')",
        )
        .await
        .unwrap();
    assert_eq!(result.text, "\"Bramble Vale\"");
    assert_eq!(result.origin, base);
    assert!(result.marked().contains("<<<untrusted-page-content"));
    let nested = agent
        .automation()
        .run_page_script(
            &tab,
            "Promise.resolve({list: [document.querySelector('#who').value, {ok: true}]})",
        )
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&nested.text).unwrap(),
        json!({"list": ["Bramble Vale", {"ok": true}]})
    );
    assert_eq!(
        agent
            .automation()
            .run_page_script(&other, read)
            .await
            .unwrap()
            .text,
        initial
    );
    assert_eq!(
        agent
            .automation()
            .run_page_script(&tab, "null")
            .await
            .unwrap()
            .text,
        "null"
    );
    for (source, wanted) in [
        ("throw Error('fictional-thrown-detail')", "threw"),
        ("Promise.reject('fictional-rejected-detail')", "rejected"),
        ("const x = {}; x.self = x; x", "serializable"),
    ] {
        let error = agent
            .automation()
            .run_page_script(&tab, source)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains(wanted), "{error}");
        assert!(!error.contains("fictional-"), "{error}");
    }

    let steps: Vec<Step> = serde_json::from_value(json!([{
        "step": "fill", "selector": "#who", "secret": "demo"
    }]))
    .unwrap();
    let secrets = [(
        "demo".into(),
        SecretValue("fictional-retained-value".into()),
    )]
    .into();
    let report = agent
        .automation()
        .workflow_with_secrets(&tab, steps, secrets)
        .await
        .unwrap();
    assert_eq!(report.failed, None);
    let evidence = agent
        .automation()
        .run_page_script(
            &tab,
            "({field: document.querySelector('#who').value, apiKey: 'fictional-key'})",
        )
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&evidence.text).unwrap(),
        json!({"field": "[secret]", "apiKey": "[redacted]"})
    );

    agent
        .automation()
        .run_page_script(
            &tab,
            "globalThis.fixtureCheck = () => 'fictional-source-only'; 0",
        )
        .await
        .unwrap();
    let scripts = agent
        .inspect()
        .scripts(
            &tab,
            clast_browser_sdk::ScriptsQuery {
                search: Some("fictional-source-only".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(
        scripts.matches.is_empty(),
        "script inspection returned command source"
    );

    let (events, _) = owner
        .automation()
        .journal_show(&grant.workspace, None)
        .await
        .unwrap();
    assert!(events.iter().any(|event| event.op == "run_page_script"));
    let journal = serde_json::to_string(&events).unwrap();
    for hidden in [
        "fictional-source-marker",
        "Bramble Vale",
        "fictional-thrown-detail",
        "fictional-rejected-detail",
    ] {
        assert!(!journal.contains(hidden), "{journal}");
    }
}

#[tokio::test]
async fn page_script_in_flight_is_interrupted_by_takeover() {
    let service = Service::start().await;
    let mut owner = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let grant = owner
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium).private_test())
        .await
        .unwrap();
    let mut agent = Client::connect(&service.socket, &grant.token)
        .await
        .unwrap();
    let mut host = Client::connect(&service.socket, &grant.host_token)
        .await
        .unwrap();
    let tab = agent.open_tab(None).await.unwrap();
    let run = agent.automation().run_page_script(
        &tab,
        "document.title = 'fixture running'; new Promise(() => {})",
    );
    let take = async {
        while host.tab_info(&tab).await.unwrap().title.text != "fixture running" {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        host.browser().take_over(&tab).await.unwrap();
    };
    let (result, ()) =
        tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(run, take) })
            .await
            .unwrap();
    assert_eq!(
        result.unwrap_err().code(),
        Some(ErrorCode::UnderHumanControl)
    );
    host.browser().hand_back(&tab).await.unwrap();
    assert_eq!(
        agent
            .automation()
            .run_page_script(&tab, "5")
            .await
            .unwrap()
            .text,
        "5"
    );
}
