//! What a page keeps of a password, also once its field is gone: snapshots,
//! the journal, saved workflows and replies about the tab hide it.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use clast_browser_sdk::{
    Client, Condition, ErrorCode, NetworkFilter, Notice, SecretValue, SnapshotScope, Step, Tab,
    Target, WorkspaceEngine, WorkspaceOptions,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::{Service, journaling, journaling_service, ref_of, save_all};

const PASSWORD: &str = "Hunter22";

/// Serves, on every name that ends in `.localhost`, a page whose button
/// removes its password field and copies the value to its text, to a button
/// and to a link's host. Answers the port.
///
/// `/filled` comes with the value in the field; `/framed` has the page in a
/// frame, which then navigates away and tells the page the value. `/copied`
/// puts the value in its address, title and console; `/untitled` leaves the
/// title to the browser, which shows the address. `/changing` comes with
/// another value after its first visit.
async fn serve() -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let visits = Arc::new(AtomicUsize::new(0));
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let visits = visits.clone();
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
                    "/copied" => "<title>Login</title>\
                         <label>Code <input id=c type=password></label>\
                         <button onclick=\"const v = c.value; document.title = 'T ' + v;\
                         history.pushState({}, '', '/extra/' + v + '?q=' + v + '#' + v);\
                         console.log('log ' + v); a.href = 'http://' + v + '.localhost:' + location.port + '/untitled';\
                         a.textContent = 'Leave'\">Show</button><a id=a></a>"
                        .to_owned(),
                    "/untitled" => "<button>Go on</button><a id=a>Self</a>\
                         <script>a.href = location.href; console.log('at ' + location.href);\
                         fetch('/next')</script>"
                        .to_owned(),
                    "/next" => {
                        "<title>Next</title><button>Go on</button><input value=Hunter22-key>"
                            .to_owned()
                    }
                    _ => {
                        let value = match path {
                            "/filled" => PASSWORD,
                            "/changing" => match visits.fetch_add(1, Ordering::Relaxed) {
                                0 => PASSWORD,
                                _ => "Other33",
                            },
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
async fn shows(agent: &mut Client, tab: &Tab, what: &str) -> String {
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

/// An agent checks for the text a snapshot shows it. Any hidden value reads
/// `[secret]` there, so the replay has to give the text.
#[tokio::test]
async fn a_saved_check_for_a_hidden_text_fails_on_another_hidden_value() {
    let (service, port) = (journaling_service().await, serve().await);
    let (mut owner, mut agent, session) = journaling(&service).await;
    let page = format!("http://a.localhost:{port}/changing");
    let tab = agent.open_tab(Some(&page)).await.unwrap();
    let text = agent.snapshot(&tab).await.unwrap().content.text;
    agent
        .click(&tab, &ref_of(&text, "button \"Show\""))
        .await
        .unwrap();
    let shown = || Condition::Text("Typed [secret]".into());
    let checks = [
        Step::Wait {
            until: shown(),
            timeout_ms: Some(1000),
        },
        Step::Assert { that: shown() },
    ];
    let report = agent.automation().workflow(&tab, checks).await.unwrap();
    assert_eq!(report.failed, None, "{report:?}");
    let saved = save_all(&mut owner, &session, "shown").await;
    assert_eq!(saved.variables, ["text_1", "text_2"]);
    let file = std::fs::read_to_string(&saved.path).unwrap();
    assert!(!file.contains("[secret]"), "{file}");

    let mut replay = async |given: &[(&str, &str)]| {
        let vars = given.iter().map(|(k, v)| ((*k).into(), (*v).into()));
        owner
            .automation()
            .run_saved(&session, None, "shown", vars.collect(), Default::default())
            .await
    };
    // The page now shows "Typed [secret]" for another value.
    let given = [("text_1", "Typed"), ("text_2", "Typed Hunter22")];
    let failed = replay(&given).await.unwrap().failed.unwrap();
    assert_eq!(
        (failed.step, failed.error.code),
        (4, ErrorCode::AssertionFailed),
        "{failed:?}"
    );
    let given = [("text_1", "Typed"), ("text_2", "Typed")];
    let report = replay(&given).await.unwrap();
    assert_eq!(report.failed, None, "{report:?}");
    let failed = replay(&[]).await.unwrap().failed.unwrap();
    assert!(failed.error.message.contains("text_1"), "{failed:?}");
    let refused = replay(&[("text_1", "[secret]")]).await.unwrap_err();
    assert_eq!(refused.code(), Some(ErrorCode::BadRequest), "{refused}");
}

/// #731: a text condition finds what the session's snapshots show. What is
/// kept of the workflow hides the password in every session.
#[tokio::test]
async fn a_text_check_finds_a_revealed_password_only_where_a_snapshot_shows_it() {
    tokio::join!(checks_a_text(true), checks_a_text(false));
}

async fn checks_a_text(revealed: bool) {
    let (service, port) = (journaling_service().await, serve().await);
    let owner = &mut Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let mut options = WorkspaceOptions::new(WorkspaceEngine::Chromium);
    if revealed {
        options = options.show_revealed_passwords();
    }
    let grant = owner.create_workspace_on(options).await.unwrap();
    let agent = &mut Client::connect(&service.socket, &grant.token)
        .await
        .unwrap();
    let page = format!("http://a.localhost:{port}/filled");
    let tab = agent.open_tab(Some(&page)).await.unwrap();
    let text = agent.snapshot(&tab).await.unwrap().content.text;
    let show = ref_of(&text, "button \"Show\"");
    agent.click(&tab, &show).await.unwrap();
    let text = shows(agent, &tab, "Typed ").await;

    for shown in ["Typed Hunter22", "unter2", "Typed [secret]"] {
        let found = text.contains(shown);
        assert_eq!(found, revealed != shown.contains("[secret]"), "{text}");
        let that = || Condition::Text(shown.into());
        let wait = Step::Wait {
            until: that(),
            timeout_ms: Some(if found { 10_000 } else { 500 }),
        };
        for (step, code) in [
            (wait, ErrorCode::Timeout),
            (Step::Assert { that: that() }, ErrorCode::AssertionFailed),
        ] {
            let report = agent.automation().workflow(&tab, [step]).await.unwrap();
            let failed = report.failed.as_ref().map(|failed| failed.error.code);
            assert_eq!(failed, (!found).then_some(code), "{revealed} {report:?}");
        }
    }

    let gone = Step::Assert {
        that: Condition::Text("Not there".into()),
    };
    let report = agent.automation().workflow(&tab, [gone]).await.unwrap();
    assert!(report.failed.is_some(), "{report:?}");
    // A screenshot shows the page as it is.
    let mut snapshots = 0;
    for evidence in &report.evidence {
        let kept = agent.automation().evidence(&evidence.handle).await.unwrap();
        let kept = format!("{kept:?}");
        snapshots += usize::from(kept.contains("Typed [secret]"));
        assert!(!kept.contains(PASSWORD), "{revealed} {kept}");
    }
    assert_eq!(snapshots, 1, "{report:?}");
    // The journal writes a moment later, and keeps the checks that passed.
    let passed = if revealed { 4 } else { 2 };
    let deadline = Instant::now() + Duration::from_secs(60);
    let journal = loop {
        assert!(Instant::now() < deadline, "the journal never caught up");
        let journal = std::fs::read_dir(service.state.path().join("state/journal"))
            .into_iter()
            .flatten()
            .map(|file| std::fs::read_to_string(file.unwrap().path()).unwrap())
            .collect::<String>();
        if journal.matches("\"op\":\"workflow\"").count() == passed {
            break journal;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert!(journal.contains("[secret]\""), "{journal}");
    assert!(!journal.contains("unter2"), "{revealed} {journal}");
}

/// An earlier password can be a part of a secret the page then shows, or end
/// in its start, and the tab can close before the workflow ends.
#[tokio::test]
async fn an_extract_hides_a_secret_that_shares_a_part_with_a_password_and_its_origin() {
    tokio::join!(extracts_no("Hunter22-key"), extracts_no("22-key"));
}

async fn extracts_no(secret: &str) {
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
    let secrets = [("s".into(), SecretValue(secret.into()))].into();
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

/// Types the password at `/copied` and has the page copy it.
async fn copied(agent: &mut Client, port: u16) -> Tab {
    let page = format!("http://a.localhost:{port}/copied");
    let tab = agent.open_tab(Some(&page)).await.unwrap();
    let text = agent.snapshot(&tab).await.unwrap().content.text;
    let field = ref_of(&text, "textbox \"Code\"");
    agent.fill(&tab, &field, PASSWORD).await.unwrap();
    agent
        .click(&tab, &ref_of(&text, "button \"Show\""))
        .await
        .unwrap();
    shows(agent, &tab, "\"Leave\"").await;
    tab
}

/// Everything the replies about `tab` say of its address, title and console.
async fn told(agent: &mut Client, tab: &Tab) -> [String; 4] {
    let info = agent.tab_info(tab).await.unwrap();
    let listed = agent.list_tabs().await.unwrap();
    let here = [Step::Assert {
        that: Condition::Url("localhost".into()),
    }];
    let report = agent.automation().workflow(tab, here).await.unwrap();
    let console = agent.inspect().console(tab, None).await.unwrap();
    [
        format!("{} {} {}", info.url, info.title.text, info.title.origin),
        format!("{listed:?}"),
        format!("{:?} {:?}", report.url, report.title),
        format!("{console:?}"),
    ]
}

#[tokio::test]
async fn replies_about_a_tab_hide_a_password_the_page_copied() {
    let (service, port) = (Service::start().await, serve().await);
    let agent = &mut service.workspace().await;
    let tab = copied(agent, port).await;
    let origin = format!("http://a.localhost:{port}");
    let all = told(agent, &tab).await;
    assert_eq!(
        all[0],
        format!("{origin}/extra/[secret]?q=[secret]#[secret] T [secret] {origin}")
    );
    for (reply, shown) in all
        .iter()
        .zip(["T [secret]", "T [secret]", "T [secret]", "log [secret]"])
    {
        assert!(
            !reply.contains(PASSWORD) && reply.contains(shown),
            "{reply}"
        );
    }

    // The next page's host holds it, in lowercase, and so does the title the
    // browser gives a page without one.
    let text = agent.snapshot(&tab).await.unwrap().content.text;
    agent
        .click(&tab, &ref_of(&text, "link \"Leave\""))
        .await
        .unwrap();
    let text = shows(agent, &tab, "link \"Self\"").await;
    let host = format!("[secret].localhost:{port}");
    let all = told(agent, &tab).await;
    assert_eq!(
        all[0],
        format!("http://{host}/untitled {host}/untitled http://{host}")
    );
    let requests = agent
        .inspect()
        .network(&tab, NetworkFilter::default())
        .await;
    let requests = requests.unwrap().requests;
    let fetched = requests.iter().find(|r| r.url.ends_with("/next")).unwrap();
    let details = agent
        .inspect()
        .request_details(&tab, &fetched.id, None)
        .await
        .unwrap();
    let link = Target::Ref(ref_of(&text, "link \"Self\""));
    let found = agent.inspect().element(&tab, link, None, None).await;
    let traffic = [
        format!("{requests:?}"),
        format!("{details:?}"),
        found.unwrap().html,
    ];
    for reply in all.iter().chain(&traffic) {
        assert!(!reply.to_lowercase().contains("hunter22"), "{reply}");
        assert!(reply.contains(&format!("{host}/")), "{reply}");
    }

    // Calls still use the tab's real address.
    let real = [Step::Assert {
        that: Condition::Url("//hunter22.localhost".into()),
    }];
    let report = agent.automation().workflow(&tab, real).await.unwrap();
    assert_eq!(report.failed, None, "{report:?}");
    agent.reload(&tab).await.unwrap();
    agent.back(&tab).await.unwrap();
}

/// The browser encodes a host's letters outside ASCII.
#[tokio::test]
async fn a_host_hides_a_password_with_letters_outside_ascii() {
    let (service, port) = (Service::start().await, serve().await);
    let agent = &mut service.workspace().await;
    let page = format!("http://a.localhost:{port}/copied");
    let tab = agent.open_tab(Some(&page)).await.unwrap();
    let text = agent.snapshot(&tab).await.unwrap().content.text;
    let field = ref_of(&text, "textbox \"Code\"");
    agent.fill(&tab, &field, "Bücher22").await.unwrap();
    agent
        .click(&tab, &ref_of(&text, "button \"Show\""))
        .await
        .unwrap();
    let text = shows(agent, &tab, "\"Leave\"").await;
    agent
        .click(&tab, &ref_of(&text, "link \"Leave\""))
        .await
        .unwrap();
    let mut all = vec![shows(agent, &tab, "link \"Self\"").await];
    all.push(agent.snapshot(&tab).await.unwrap().url);
    all.extend(told(agent, &tab).await);
    for reply in &all {
        let reply = reply.to_lowercase();
        assert!(!reply.contains("cher22"), "{reply}");
    }
    assert_eq!(all[1], format!("http://[secret].localhost:{port}/untitled"));
}

/// A browser that sleeps lists its tabs without a page, and loads them again.
#[tokio::test]
async fn a_tab_of_a_browser_that_slept_still_hides_its_password() {
    let service = Service::launch(|cmd| {
        cmd.args(["--unload-idle-after", "1s", "--engine-sleep-after", "1s"]);
    })
    .await;
    let port = serve().await;
    let agent = &mut service.workspace().await;
    let tab = copied(agent, port).await;
    let text = agent.snapshot(&tab).await.unwrap().content.text;
    // A page that got input stays loaded.
    agent
        .click(&tab, &ref_of(&text, "link \"Leave\""))
        .await
        .unwrap();
    let host = format!("[secret].localhost:{port}/untitled");
    let deadline = Instant::now() + Duration::from_secs(60);
    while !service.browsers().is_empty() {
        assert!(Instant::now() < deadline, "the idle browser never slept");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let asleep = format!("{:?}", agent.list_tabs().await.unwrap());
    assert!(service.browsers().is_empty(), "the list woke it");
    assert!(
        !asleep.contains("hunter22") && asleep.contains(&host),
        "{asleep}"
    );

    let next = agent.snapshot(&tab).await.unwrap();
    let hidden = format!("http://{host}");
    assert_eq!(next.url, hidden);
    assert!(
        matches!(agent.take_notice(), Some(Notice::Reloaded { url, .. }) if url == hidden),
        "the notice shows it"
    );
    assert_eq!(agent.tab_info(&tab).await.unwrap().url, hidden);
}

#[tokio::test]
async fn a_session_that_shows_revealed_passwords_shows_them_about_a_tab() {
    let (service, port) = (Service::start().await, serve().await);
    let mut owner = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let options = WorkspaceOptions::new(WorkspaceEngine::Chromium).show_revealed_passwords();
    let grant = owner.create_workspace_on(options).await.unwrap();
    let mut agent = Client::connect(&service.socket, &grant.token)
        .await
        .unwrap();
    let tab = copied(&mut agent, port).await;
    for reply in told(&mut agent, &tab).await {
        assert!(
            reply.contains(PASSWORD) && !reply.contains("[secret]"),
            "{reply}"
        );
    }
}
