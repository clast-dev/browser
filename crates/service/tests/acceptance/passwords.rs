//! What a page keeps of a password once its field is gone: snapshots, the
//! journal and saved workflows hide it.

use std::time::{Duration, Instant};

use clast_browser_sdk::{
    Client, Condition, SecretValue, SnapshotScope, Step, Target, WorkspaceEngine, WorkspaceOptions,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::{Service, journaling, journaling_service, ref_of};

const PASSWORD: &str = "Hunter22";

/// Serves, on every name that ends in `.localhost`, a page whose button
/// removes its password field and copies the value to its text, to a button
/// and to a link's host. Answers the port.
///
/// `/filled` comes with the value in the field; `/framed` has the page in a
/// frame, which then navigates away and tells the page the value.
async fn serve() -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut request = [0; 4096];
                let read = stream.read(&mut request).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&request[..read]).into_owned();
                let path = request.split(' ').nth(1).unwrap_or_default();
                let body = match path {
                    "/framed" => "<title>Outer</title><p id=o></p>\
                         <iframe title=Login src=/frame></iframe>\
                         <script>onmessage = (e) => o.textContent = 'Heard ' + e.data;</script>"
                        .to_owned(),
                    "/next" => {
                        "<title>Next</title><button>Go on</button><input value=Hunter22-key>"
                            .to_owned()
                    }
                    _ => {
                        let value = match path {
                            "/filled" => PASSWORD,
                            _ => "",
                        };
                        let then = match path {
                            "/frame" => "parent.postMessage(v, '*'); location = '/next';",
                            _ => "",
                        };
                        format!(
                            "<title>Login</title>\
                             <label>Code <input id=c type=password value='{value}'></label>\
                             <button onclick=\"const v = c.value; c.remove();\
                             o.textContent = 'Typed ' + v; b.textContent = 'Copy ' + v;\
                             a.href = 'http://' + v + '.localhost:{port}/next'; {then}\">Show</button>\
                             <p id=o></p><p>12 items</p><button id=b data-testid=copy>Copy</button><a id=a>Leave</a>"
                        )
                    }
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    });
    port
}

/// The snapshot, once it contains `what`.
async fn shows(agent: &mut Client, tab: &clast_browser_sdk::Tab, what: &str) -> String {
    for _ in 0..200 {
        // A navigation meanwhile refuses the read.
        if let Ok(snapshot) = agent.snapshot(tab).await
            && snapshot.content.text.contains(what)
        {
            return snapshot.content.text;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the page never showed {what}");
}

#[tokio::test]
async fn a_snapshot_hides_a_password_whose_field_is_gone() {
    let (service, port) = (Service::start().await, serve().await);
    let agent = &mut service.workspace().await;
    let page = format!("http://a.localhost:{port}/");
    let tab = agent.open_tab(Some(&page)).await.unwrap();
    let text = agent.snapshot(&tab).await.unwrap().content.text;
    let field = ref_of(&text, "textbox \"Code\"");
    agent.fill(&tab, &field, PASSWORD).await.unwrap();
    agent
        .click(&tab, &ref_of(&text, "button \"Show\""))
        .await
        .unwrap();
    let text = shows(agent, &tab, "Typed ").await;
    assert!(text.contains("text \"Typed [secret]\""), "{text}");
    assert!(!text.contains(PASSWORD), "{text}");

    // A part of the page, which holds no field and never did.
    let copy = ref_of(&text, "button \"Copy [secret]\"");
    let part = SnapshotScope {
        root: Some(Target::Ref(copy.clone())),
        ..Default::default()
    };
    let part = agent.snapshot_scoped(&tab, part).await.unwrap();
    let part = part.content.text;
    assert_eq!(part, format!("- button \"Copy [secret]\" [ref={copy}]\n"));
    // No selector offers the hidden name.
    let found = agent
        .inspect()
        .element(&tab, Target::Ref(copy), None, None)
        .await
        .unwrap();
    let found = format!("{found:?}");
    assert!(
        !found.contains(PASSWORD) && !found.contains("name: \"Copy"),
        "{found}"
    );

    // The next page's host holds it, in lowercase.
    let leave = ref_of(&text, "link \"Leave\"");
    agent.click(&tab, &leave).await.unwrap();
    shows(agent, &tab, "Go on").await;
    let next = agent.snapshot(&tab).await.unwrap();
    let hidden = format!("http://[secret].localhost:{port}");
    assert_eq!(next.url, format!("{hidden}/next"));
    assert_eq!(next.content.origin, hidden);
}

#[tokio::test]
async fn a_short_password_leaves_ordinary_text_alone() {
    let (service, port) = (Service::start().await, serve().await);
    let agent = &mut service.workspace().await;
    let page = format!("http://a.localhost:{port}/");
    let tab = agent.open_tab(Some(&page)).await.unwrap();
    let text = agent.snapshot(&tab).await.unwrap().content.text;
    let field = ref_of(&text, "textbox \"Code\"");
    agent.fill(&tab, &field, "12").await.unwrap();
    agent
        .click(&tab, &ref_of(&text, "button \"Show\""))
        .await
        .unwrap();
    let text = shows(agent, &tab, "Typed ").await;
    assert!(text.contains("\"12 items\""), "{text}");
}

#[tokio::test]
async fn a_snapshot_hides_a_password_whose_frame_navigated() {
    let (service, port) = (Service::start().await, serve().await);
    let agent = &mut service.workspace().await;
    let page = format!("http://a.localhost:{port}/framed");
    let tab = agent.open_tab(Some(&page)).await.unwrap();
    let text = shows(agent, &tab, "\"Code\"").await;
    let field = ref_of(&text, "textbox \"Code\"");
    agent.fill(&tab, &field, PASSWORD).await.unwrap();
    agent
        .click(&tab, &ref_of(&text, "button \"Show\""))
        .await
        .unwrap();
    // The message can come after the frame's next page.
    shows(agent, &tab, "Go on").await;
    let text = shows(agent, &tab, "Heard ").await;
    assert!(text.contains("\"Heard [secret]\""), "{text}");
    assert!(!text.contains(PASSWORD), "{text}");
}

/// The field came filled: no call typed what the page then copies.
#[tokio::test]
async fn the_journal_hides_a_password_no_call_typed() {
    let (service, port) = (journaling_service().await, serve().await);
    let (mut owner, mut agent, session) = journaling(&service).await;
    let page = format!("http://a.localhost:{port}/filled");
    let tab = agent.open_tab(Some(&page)).await.unwrap();
    let text = agent.snapshot(&tab).await.unwrap().content.text;
    agent
        .click(&tab, &ref_of(&text, "button \"Show\""))
        .await
        .unwrap();
    let text = shows(&mut agent, &tab, "Typed ").await;
    agent
        .click(&tab, &ref_of(&text, "button \"Copy"))
        .await
        .unwrap();
    agent
        .click(&tab, &ref_of(&text, "link \"Leave\""))
        .await
        .unwrap();
    let text = shows(&mut agent, &tab, "Go on").await;
    agent
        .click(&tab, &ref_of(&text, "button \"Go on\""))
        .await
        .unwrap();
    // A check of the address, written as the page has it.
    let there = ["//hunter22.localhost", "hunter22.localhost:"].map(|part| Step::Assert {
        that: Condition::Url(part.into()),
    });
    let report = agent.automation().workflow(&tab, there).await.unwrap();
    assert_eq!(report.failed, None, "{report:?}");
    // The journal writes a moment later.
    let deadline = Instant::now() + Duration::from_secs(60);
    let events = loop {
        assert!(Instant::now() < deadline, "the journal never caught up");
        let (events, _) = (owner.automation().journal_show(&session, None))
            .await
            .unwrap();
        if events.iter().any(|e| e.op == "workflow") {
            break events;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    let clicks: Vec<_> = events.iter().filter(|e| e.op == "click").collect();
    let name = |i: usize| clicks[i].target.as_ref().unwrap().name.as_deref();
    assert_eq!(name(0), Some("Show"));
    assert_eq!(name(1), Some("Copy [secret]"));
    assert_eq!(name(3), Some("Go on"));
    assert_eq!(clicks[1].url.as_deref(), Some(&*page));
    assert_eq!(clicks[3].url.as_deref(), Some("[secret]"));

    let (first, last) = (&events[0].id, &events.last().unwrap().id);
    let saved = owner
        .automation()
        .journal_save(&session, first, last, "login", false)
        .await
        .unwrap();
    let workflow = std::fs::read_to_string(&saved.path).unwrap();
    assert!(workflow.contains("\"copy\""), "{workflow}");
    // The hidden addresses are the replay's to give.
    let given: std::collections::BTreeSet<_> = saved.variables.iter().collect();
    assert!(given.len() >= 2, "{saved:?}");
    for variable in given {
        let uses = workflow.matches(&format!("{{{variable}}}")).count();
        assert_eq!(uses, 1, "{variable}: {workflow}");
    }
    assert!(!workflow.contains("[secret]"), "{workflow}");
    let journal = std::fs::read_dir(service.state.path().join("state/journal"))
        .unwrap()
        .map(|file| std::fs::read_to_string(file.unwrap().path()).unwrap())
        .collect::<String>();
    assert!(journal.contains("\"Go on\""), "{journal}");
    for kept in [workflow, journal, format!("{events:?}")] {
        assert!(!kept.to_lowercase().contains("hunter22"), "{kept}");
    }
}

/// An earlier password can be a part of a secret the page then shows, and
/// the tab can close before the workflow ends.
#[tokio::test]
async fn an_extract_hides_a_secret_that_holds_a_password_and_its_origin() {
    let (service, port) = (Service::start().await, serve().await);
    let agent = &mut service.workspace().await;
    let page = format!("http://a.localhost:{port}/filled");
    let tab = agent.open_tab(Some(&page)).await.unwrap();
    let text = agent.snapshot(&tab).await.unwrap().content.text;
    agent
        .click(&tab, &ref_of(&text, "button \"Show\""))
        .await
        .unwrap();
    let text = shows(agent, &tab, "Typed ").await;
    let leave = ref_of(&text, "link \"Leave\"");
    agent.click(&tab, &leave).await.unwrap();
    shows(agent, &tab, "Go on").await;
    let steps = [
        Step::Extract {
            target: Target::Selector("body".into()),
        },
        Step::Press {
            target: None,
            key: "Escape".into(),
        },
    ];
    let secrets = [("s".into(), SecretValue("Hunter22-key".into()))].into();
    let report = agent
        .automation()
        .workflow_with_secrets(&tab, steps, secrets)
        .await
        .unwrap();
    let read = &report.extracted[0].text;
    assert!(read.text.contains("Go on"), "{report:?}");
    assert!(!read.text.contains("-key"), "{report:?}");
    assert_eq!(read.origin, format!("http://[secret].localhost:{port}"));
    let handle = &report.evidence[0].handle;
    let kept = format!("{:?}", agent.automation().evidence(handle).await.unwrap());
    assert!(
        !kept.contains("-key") && !kept.to_lowercase().contains("hunter22"),
        "{kept}"
    );
}

#[tokio::test]
async fn a_session_that_shows_revealed_passwords_still_does() {
    let (service, port) = (Service::start().await, serve().await);
    let mut owner = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let options = WorkspaceOptions::new(WorkspaceEngine::Chromium).show_revealed_passwords();
    let grant = owner.create_workspace_on(options).await.unwrap();
    let mut agent = Client::connect(&service.socket, &grant.token)
        .await
        .unwrap();
    let page = format!("http://a.localhost:{port}/filled");
    let tab = agent.open_tab(Some(&page)).await.unwrap();
    let text = agent.snapshot(&tab).await.unwrap().content.text;
    agent
        .click(&tab, &ref_of(&text, "button \"Show\""))
        .await
        .unwrap();
    let text = shows(&mut agent, &tab, "Typed ").await;
    assert!(text.contains("\"Typed Hunter22\""), "{text}");
    let leave = ref_of(&text, "link \"Leave\"");
    agent.click(&tab, &leave).await.unwrap();
    shows(&mut agent, &tab, "Go on").await;
    let next = agent.snapshot(&tab).await.unwrap();
    assert_eq!(next.url, format!("http://hunter22.localhost:{port}/next"));
}
