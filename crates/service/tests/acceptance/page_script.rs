use super::*;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};

async fn raw_script(service: &Service, token: &str, tab: &Tab) -> Value {
    raw_script_with(service, token, tab, "document.title = 'changed'", None).await
}

async fn raw_script_with(
    service: &Service,
    token: &str,
    tab: &Tab,
    source: &str,
    timeout_ms: Option<Value>,
) -> Value {
    let stream = clast_browser_os::local::Stream::connect(&service.socket)
        .await
        .unwrap();
    let mut wire = BufReader::new(stream);
    let mut op = json!({"op": "run_page_script", "tab": tab.0, "source": source});
    if let Some(timeout_ms) = timeout_ms {
        op["timeout_ms"] = timeout_ms;
    }
    for (message, kind) in [
        (
            json!({"type": "hello", "protocol": clast_browser_protocol::PROTOCOL_VERSION, "token": token}),
            "welcome",
        ),
        (json!({"type": "request", "id": 1, "op": op}), "response"),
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
async fn page_script_refuses_large_primitive_strings_and_recovers() {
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
    let tab = agent.open_tab(None).await.unwrap();
    for source in ["'x'.repeat(8 << 20)", "throw 'x'.repeat(8 << 20)"] {
        let error = agent
            .automation()
            .run_page_script(&tab, source, None)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("too large"), "{error}");
        let result = agent
            .automation()
            .run_page_script(&tab, "6 * 7", None)
            .await
            .unwrap();
        assert_eq!(result.content.text, "42");
    }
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
    assert_eq!(reply["ok"]["outcome"], "returned");
    assert_eq!(reply["ok"]["text"], "\"changed\"");
}

#[tokio::test]
async fn page_script_timeout_applies_to_the_run_and_rejects_bad_values_before_eval() {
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
    let tab = agent.open_tab(None).await.unwrap();
    for timeout in [
        json!(99),
        json!(30001),
        json!(-10),
        json!(100.5),
        json!("100"),
        Value::Null,
    ] {
        let reply = raw_script_with(
            &service,
            &grant.token,
            &tab,
            "document.title = 'ran'",
            Some(timeout),
        )
        .await;
        assert_eq!(reply["err"]["code"], "bad_request", "{reply}");
    }
    let longest = format!("7;{}", " ".repeat((32 << 10) - 2));
    for source in ["", " \n", &format!("{longest} ")] {
        let reply = raw_script_with(&service, &grant.token, &tab, source, None).await;
        assert_eq!(reply["err"]["code"], "bad_request", "{reply}");
    }
    let reply = raw_script_with(&service, &grant.token, &tab, &longest, None).await;
    assert_eq!(reply["ok"]["text"], "7", "{reply}");
    assert_ne!(agent.tab_info(&tab).await.unwrap().title.text, "ran");
    let reply = raw_script_with(
        &service,
        &grant.token,
        &tab,
        "new Promise(() => {})",
        Some(json!(100)),
    )
    .await;
    assert_eq!(reply["err"]["code"], "timeout", "{reply}");
    // Chromium cannot stop this getter: it runs while the error is formatted.
    // Only this tab's page is unloaded.
    let other = agent.open_tab(None).await.unwrap();
    let source = "throw Object.defineProperty(new Error(), 'name', {get() { for (;;) {} }})";
    let reply = raw_script_with(&service, &grant.token, &tab, source, Some(json!(1000))).await;
    assert_eq!(reply["err"]["code"], "timeout", "{reply}");
    let message = reply["err"]["message"].as_str().unwrap();
    assert!(message.contains("loads it again"), "{reply}");
    let reply = raw_script_with(&service, &grant.token, &other, "6", None).await;
    assert_eq!(reply["ok"]["text"], "6", "{reply}");

    // This outlasts the previous two-second default.
    let delayed = "new Promise(resolve => setTimeout(() => resolve(7), 2200))";
    let reply = raw_script_with(&service, &grant.token, &tab, delayed, None).await;
    assert_eq!(reply["ok"]["text"], "7", "{reply}");
    let reply = raw_script_with(&service, &grant.token, &tab, "8", Some(json!(30000))).await;
    assert_eq!(reply["ok"]["text"], "8", "{reply}");
    let multiplex = Client::connect_negotiated(&service.socket, &grant.token)
        .await
        .unwrap();
    let timed_out = multiplex
        .multiplex()
        .unwrap()
        .run_page_script(&tab, "new Promise(() => {})", Some(100))
        .await
        .unwrap_err();
    assert_eq!(timed_out.code(), Some(ErrorCode::Timeout));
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
        .run_page_script(&other, read, None)
        .await
        .unwrap()
        .content
        .text;
    let multiplex = Client::connect_negotiated(&service.socket, &grant.token)
        .await
        .unwrap();
    assert_eq!(
        multiplex
            .multiplex()
            .unwrap()
            .run_page_script(&other, read, Some(30000))
            .await
            .unwrap()
            .content
            .text,
        initial,
    );
    let result = agent
        .automation().run_page_script(
            &tab,
            "/* fictional-source-marker */ document.querySelector('#who').value = ['Bramble', 'Vale'].join(' ')",
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        result.outcome,
        clast_browser_sdk::PageScriptOutcome::Returned
    );
    assert_eq!(result.content.text, "\"Bramble Vale\"");
    assert_eq!(result.content.origin, base);
    assert!(
        result
            .content
            .marked()
            .contains("<<<untrusted-page-content")
    );
    let nested = agent
        .automation()
        .run_page_script(
            &tab,
            "Promise.resolve({list: [document.querySelector('#who').value, {ok: true}]})",
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&nested.content.text).unwrap(),
        json!({"list": ["Bramble Vale", {"ok": true}]})
    );
    agent
        .automation()
        .run_page_script(
            &tab,
            "globalThis.rejectFixture = () => Promise.reject(Error('fictional-callback-detail')); void 0",
            None,
        )
        .await
        .unwrap();
    let reply = raw_script_with(&service, &grant.token, &tab, "rejectFixture()", None).await;
    assert_eq!(reply["ok"]["outcome"], "rejected", "{reply}");
    assert_eq!(reply["ok"]["text"], "Error: fictional-callback-detail");
    assert_eq!(
        agent
            .automation()
            .run_page_script(&other, read, None)
            .await
            .unwrap()
            .content
            .text,
        initial
    );
    assert_eq!(
        agent
            .automation()
            .run_page_script(&tab, "null", None)
            .await
            .unwrap()
            .content
            .text,
        "null"
    );
    for (source, outcome, expected) in [
        (
            "throw Error('fictional-thrown-detail')",
            "threw",
            "Error: fictional-thrown-detail",
        ),
        (
            "Promise.reject('fictional-rejected-detail')",
            "rejected",
            "fictional-rejected-detail",
        ),
        ("Promise.resolve(undefined)", "undefined", ""),
        ("null", "returned", "null"),
        ("NaN", "returned", "null"),
        ("-0", "returned", "0"),
        ("throw null", "threw", "null"),
        ("throw 42n", "threw", "42"),
        (
            "let = /* fictional-syntax-source */",
            "threw",
            "SyntaxError:",
        ),
        ("throw Symbol('sample')", "threw", "Symbol(sample)"),
    ] {
        let reply = raw_script_with(&service, &grant.token, &tab, source, None).await;
        assert_eq!(reply["ok"]["outcome"], outcome, "{reply}");
        let text = reply["ok"]["text"].as_str().unwrap();
        if expected == "SyntaxError:" {
            assert!(
                text.starts_with(expected) && text.len() > expected.len(),
                "{reply}"
            );
        } else {
            assert_eq!(text, expected);
        }
        assert!(!text.contains("clast-internal"), "{reply}");
        assert!(!text.contains("fictional-syntax-source"), "{reply}");
    }
    for source in [
        "const x = {}; x.self = x; x",
        "(() => {})",
        "Symbol('sample')",
        "42n",
    ] {
        let error = agent
            .automation()
            .run_page_script(&tab, source, None)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("serializable"), "{error}");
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
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&evidence.content.text).unwrap(),
        json!({"field": "[secret]", "apiKey": "[redacted]"})
    );
    let reply = raw_script_with(
        &service, &grant.token, &tab,
        r"throw Error(document.querySelector('#who').value + '\nAuthorization: Bearer fictional-token-123')",
        None,
    ).await;
    let text = reply["ok"]["text"].as_str().unwrap();
    assert!(
        text.contains("[secret]") && text.contains("[redacted]"),
        "{reply}"
    );
    assert!(!text.contains("fictional-token"), "{reply}");
    for source in [
        "throw Error('例'.repeat(1 << 20))",
        "Promise.reject('例'.repeat(1 << 20))",
    ] {
        let reply = raw_script_with(&service, &grant.token, &tab, source, None).await;
        let text = reply["ok"]["text"].as_str().unwrap();
        assert!(text.contains('例') && text.len() <= 2048);
    }

    agent
        .automation()
        .run_page_script(
            &tab,
            "globalThis.fixtureCheck = () => 'fictional-source-only'; 0",
            None,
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
    let console = agent.inspect().console(&tab, None).await.unwrap();
    let console = serde_json::to_string(&console).unwrap();
    for hidden in [
        "fictional-source-marker",
        "fictional-syntax-source",
        "Bramble Vale",
        "fictional-thrown-detail",
        "fictional-rejected-detail",
        "fictional-callback-detail",
        "fictional-token",
    ] {
        assert!(!journal.contains(hidden), "{journal}");
        assert!(!console.contains(hidden), "{console}");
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
        Some(2000),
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
    let stopped = result.unwrap_err();
    assert_eq!(stopped.code(), Some(ErrorCode::UnderHumanControl));
    // A pick stops a script too, and has no hand-back.
    assert!(!stopped.to_string().contains("handed_back"), "{stopped}");
    assert!(stopped.to_string().contains("run in part"), "{stopped}");
    host.browser().hand_back(&tab).await.unwrap();
    assert_eq!(
        agent
            .automation()
            .run_page_script(&tab, "5", None)
            .await
            .unwrap()
            .content
            .text,
        "5"
    );
}

#[tokio::test]
async fn a_takeover_waits_until_a_cancelled_page_script_is_cleaned_up() {
    let service = Service::start().await;
    let base = fixtures().await;
    let mut owner = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let grant = owner
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium).private_test())
        .await
        .unwrap();
    let agent = Client::connect_negotiated(&service.socket, &grant.token)
        .await
        .unwrap();
    let mut host = Client::connect(&service.socket, &grant.host_token)
        .await
        .unwrap();
    let tab = host.open_tab(None).await.unwrap();
    // Only unloading the page ends this one, about three seconds after the
    // client gives up.
    let source = "document.title = 'running'; await new Promise((r) => setTimeout(r, 300)); \
                  throw Object.defineProperty(new Error(), 'name', {get() { for (;;) {} }})";
    let run = agent
        .multiplex()
        .unwrap()
        .run_page_script(&tab, source, Some(30_000));
    let started = async {
        while host.tab_info(&tab).await.unwrap().title.text != "running" {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    };
    tokio::select! {
        ended = run => panic!("{ended:?}"),
        () = started => {}
    }
    host.browser().take_over(&tab).await.unwrap();
    let url = format!("{base}/workflow.html");
    host.navigate(&tab, &url).await.unwrap();
    // An unload that comes late would take the page the person just loaded.
    tokio::time::sleep(Duration::from_secs(3)).await;
    let snapshot = tokio::time::timeout(Duration::from_secs(5), host.snapshot(&tab))
        .await
        .expect("the page answers")
        .unwrap();
    assert!(snapshot.url.ends_with("/workflow.html"));
}
