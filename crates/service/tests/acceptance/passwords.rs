//! What a page keeps of a password, also once its field is gone: snapshots,
//! the journal, saved workflows and replies about the tab hide it.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use clast_browser_sdk::{
    AnchorLookup, Client, Condition, ElementAnchor, ErrorCode, Event, FailedStep, NetworkFilter,
    Notice, SecretValue, SnapshotScope, Step, Subscription, Tab, Target, Text, WorkflowStep,
    WorkspaceEngine, WorkspaceOptions,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::certificate_hosts::{https, private};
use super::{
    Service, agent_session, events_until, journaling, journaling_service, opened, pick_result,
    ref_of, save_all,
};

const PASSWORD: &str = "Hunter22";

/// Serves, on every name that ends in `.localhost`, a page whose button
/// removes its password field and copies the value to its text, to a button
/// and to a link's host. Answers the port.
///
/// `/filled` comes with the value in the field; `/framed` has the page in a
/// frame, which then navigates away and tells the page the value. `/copied`
/// puts the value in its address, title and console; `/untitled` leaves the
/// title to the browser, which shows the address. `/changing` comes with
/// another value after its first visit. `/telling` says the value in dialogs
/// and opens it in other tabs, and `/working?q=` is busy when told to.
/// `/held?q=` answers its first visit whole, later ones and any with `&now`
/// never to the end. `/typing` changes its field for 3 seconds before it says
/// so. `/short` has
/// two short values in fields, and a key that holds both. `/labelled` adds a
/// button with the value in its label, its section's label and its text, which
/// an anchor cuts off inside the value.
///
/// Those under `/came` put the value of a field that nobody touched in their
/// address and title: one that came with the page, one that a script adds
/// later, also in a shadow root or emptied at once, and one that a script fills,
/// also when the page then only changes a text.
/// The field of `/focused` is filled after the page loaded. Its own `focus`
/// handler shows it as text, puts the value in the address only and empties it.
/// `/moved` takes its field from a frame, shows it as text, and has it out of the
/// page for a moment.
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
                if path.starts_with("/held")
                    && (path.ends_with("&now") || visits.fetch_add(1, Ordering::Relaxed) > 0)
                {
                    // Chromium takes the start of an answer for the page.
                    let start = b"HTTP/1.1 200 OK\r\ncontent-type: text/html\r\ncontent-length: 99\r\n\r\n<p>";
                    let _ = stream.write_all(start).await;
                    std::future::pending::<()>().await;
                }
                let body = match path {
                    "/short" => "<title>Login</title><label>Code <input id=d type=password value=ab></label>\
                         <label>Old <input id=c type=password value=a></label>\
                         <button onclick=\"c.remove(); d.type = 'text'; this.textContent = 'Gone'\">Drop</button>\
                         <p>Key my-ab-data-key</p>"
                        .to_owned(),
                    "/typing" => "<title>Login</title><label>Code <input id=d type=password></label><p id=o></p>\
                         <script>let n = 0; setInterval(() => { d.value = 'typed-' + n++;\
                         d.dispatchEvent(new Event('input'));\
                         if (n === 60) o.textContent = 'Ready'; }, 50)</script>"
                        .to_owned(),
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
                    "/labelled" => "<title>Login</title>\
                         <label>Code <input id=c type=password></label>\
                         <button onclick=\"const v = c.value; o.insertAdjacentHTML('beforeend',\
                         `<section aria-label='For ${v}'><button aria-label='Copy ${v}'>\
                         ${'x'.repeat(58)} ${v}</button></section>`)\">Show</button><div id=o></div>"
                        .to_owned(),
                    "/menu" => "<title>Login</title>\
                         <label>Code <input id=c type=password></label>\
                         <button onclick=\"m.ariaLabel = 'Options ' + c.value; this.textContent = 'Shown'\">Show</button>\
                         <a href=# style=display:block><div id=m role=menu aria-label=Options>Archive</div></a>"
                        .to_owned(),
                    // The field is in a shadow root of another one, and the button in
                    // neither.
                    "/shadow" => "<title>Login</title><x-outer></x-outer>\
                         <button onclick=\"const f = document.querySelector('x-outer').shadowRoot\
                         .querySelector('x-inner').shadowRoot.querySelector('input'); const v = f.value;\
                         f.remove(); o.textContent = 'Typed ' + v; fetch('/next?' + v)\">Show</button>\
                         <p id=o></p><script>\
                         const define = (name, html) => customElements.define(name, class extends HTMLElement {\
                         connectedCallback() { this.attachShadow({ mode: 'open' }).innerHTML = html; } });\
                         define('x-inner', '<label>Code <input type=password value=Hunter22></label>');\
                         define('x-outer', '<x-inner></x-inner>');</script>"
                        .to_owned(),
                    "/telling" => format!(
                        "<title>Login</title>\
                         <label>Code <input id=c type=password></label>\
                         <button onclick=\"alert('Your code is ' + c.value)\">Tell</button>\
                         <button onclick=\"prompt('Again: ' + c.value, c.value)\">Ask</button>\
                         <button onclick=\"window.open('/next?early', 'other')\">Early</button>\
                         <button onclick=\"window.open('http://' + c.value + '.localhost:{port}/next?opened', 'other')\">Open</button>\
                         <button onclick=\"window.open('http://' + c.value + '.localhost:{port}/next?left'); window.close()\">Leave</button>\
                         <button onclick=\"window.open('/telling')\">Twin</button>\
                         <button onclick=\"window.open('http://b.localhost:{port}/telling')\">Stranger</button>\
                         <button onclick=\"document.title = 'T ' + c.value; this.textContent = 'Named'\">Name</button>\
                         <button onclick=\"location = '/working?q=' + c.value\">Go</button>\
                         <button onclick=\"location = '/held?q=' + c.value\">Hold</button>"
                    ),
                    path if path.starts_with("/came") => {
                        let field = format!("<input id=c type=password value={PASSWORD}>");
                        let page = match path {
                            "/came/parsed" => format!("{field}<script>tell(c.value)</script>"),
                            "/came/emptied" => format!(
                                "<p id=o></p><script>setTimeout(() => {{\
                                 o.innerHTML = '{field}'; tell(c.value); c.value = '' }}, 300)</script>"
                            ),
                            "/came/restored" => format!(
                                "<input id=c type=password><p id=o>Wait</p><script>\
                                 onload = () => setTimeout(() => {{ c.value = '{PASSWORD}';\
                                 const title = document.querySelector('title').firstChild;\
                                 history.replaceState({{}}, '', '?p=' + c.value);\
                                 title.data = 'T ' + c.value }}, 300)</script>"
                            ),
                            "/came/added" => format!(
                                "<p id=o></p><script>setTimeout(() => {{\
                                 o.innerHTML = '<b>{field}</b>'; tell(c.value) }}, 300)</script>"
                            ),
                            "/came/shadow" => format!(
                                "<p id=o></p><script>setTimeout(() => {{\
                                 const host = document.createElement('div');\
                                 const root = host.attachShadow({{ mode: 'open' }});\
                                 o.append(host); setTimeout(() => {{\
                                 root.innerHTML = '<b>{field}</b>';\
                                 tell(root.querySelector('input').value) }}, 50) }}, 300)</script>"
                            ),
                            _ => format!(
                                "<input id=c type=password>\
                                 <script>c.value = '{PASSWORD}'; tell(c.value)</script>"
                            ),
                        };
                        format!(
                            "<title>Login</title><script>function tell(v) {{\
                             history.replaceState({{}}, '', '?p=' + v);\
                             document.title = 'T ' + v; }}</script>{page}"
                        )
                    }
                    "/moved" => "<title>Login</title><button onclick=\"document.title = 'T ' + f.value\">Show</button>\
                         <p id=o></p><iframe id=t srcdoc='<input type=password aria-label=Code>'></iframe>\
                         <script>let f; t.onload = () => {\
                         f = t.contentDocument.querySelector('input'); document.body.append(f); t.remove();\
                         setTimeout(() => { f.type = 'text'; f.remove(); setTimeout(() => {\
                         document.body.append(f); o.textContent = 'Ready' }, 50) }, 50) }</script>"
                        .to_owned(),
                    "/focused" => format!(
                        "<title>Login</title><input id=c type=password><script>\
                         c.onfocus = () => {{ c.type = 'text';\
                         history.replaceState({{}}, '', '?p=' + c.value); c.value = ''; }};\
                         setTimeout(() => {{ c.value = '{PASSWORD}'; console.log('filled') }}, 300)\
                         </script>"
                    ),
                    path if path.starts_with("/working") => "<title>Work</title>\
                         <button onclick=work()>Work</button><p id=o></p>\
                         <script>function work() {\
                         const until = performance.now() + 200; while (performance.now() < until);\
                         o.textContent = 'Worked'; }</script>"
                        .to_owned(),
                    path if path.starts_with("/held") => "<button>Held</button>".to_owned(),
                    path if path.starts_with("/next") => {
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

/// #651: nobody edits the field, and no selector of the document finds it.
#[tokio::test]
async fn a_password_that_came_filled_in_a_nested_shadow_root_is_hidden() {
    let (service, port) = (Service::start().await, serve().await);
    let agent = &mut service.workspace().await;
    let page = format!("http://a.localhost:{port}/shadow");
    let tab = agent.open_tab(Some(&page)).await.unwrap();
    let text = agent.snapshot(&tab).await.unwrap().content.text;
    let show = ref_of(&text, "button \"Show\"");
    agent.click(&tab, &show).await.unwrap();
    let text = shows(agent, &tab, "Typed ").await;
    assert!(text.contains("text \"Typed [secret]\""), "{text}");
    let sent = async {
        loop {
            let requests = agent.inspect().network(&tab, NetworkFilter::default());
            let requests = requests.await.unwrap().requests;
            if let Some(sent) = requests.into_iter().find(|r| r.url.contains("/next")) {
                break sent.url;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let sent = tokio::time::timeout(Duration::from_secs(10), sent).await;
    let hidden = format!("http://a.localhost:{port}/next?[secret]");
    assert_eq!(sent.unwrap(), hidden);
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

/// One short password is still in its field, which the page reveals: the engine
/// hides that one only.
#[tokio::test]
async fn an_extract_hides_a_secret_whole_when_some_short_passwords_are_in_a_field() {
    let (service, port) = (Service::start().await, serve().await);
    let agent = &mut service.workspace().await;
    let page = format!("http://a.localhost:{port}/short");
    let tab = agent.open_tab(Some(&page)).await.unwrap();
    press(agent, &tab, "Drop").await.unwrap();
    let text = shows(agent, &tab, "Gone").await;
    assert!(text.contains("Key my-[secret]-data-key"), "{text}");
    let steps = [
        Step::Extract {
            target: Target::Selector("body".into()),
        },
        Step::Press {
            target: None,
            key: "Escape".into(),
        },
    ];
    let secrets = [("s".into(), SecretValue("my-ab-data-key".into()))].into();
    let report = agent.automation();
    let report = report.workflow_with_secrets(&tab, steps, secrets).await;
    let report = report.unwrap();
    let read = &report.extracted[0].text.text;
    assert!(read.contains("Key [secret]"), "{report:?}");
    assert!(!read.contains("-key"), "{report:?}");
    let handle = &report.evidence[0].handle;
    let kept = agent.automation().evidence(handle).await.unwrap();
    let kept = format!("{kept:?}");
    assert!(
        kept.contains("Key [secret]") && !kept.contains("-key"),
        "{kept}"
    );
}

/// The text an agent saw holds what the engine left of a secret.
#[tokio::test]
async fn the_journal_hides_a_secret_whole_in_a_check_beside_a_short_password() {
    checks_what_is_left_of_a_secret(None).await;
}

/// The engine hides the longer one from then on, which leaves other parts of
/// the secret.
#[tokio::test]
async fn the_journal_hides_a_secret_whole_in_a_check_before_a_longer_password() {
    let field = Target::Selector("#d".into());
    let text = Text::Plain("ab-d".into());
    let fill = Step::Fill {
        target: field,
        text,
    };
    checks_what_is_left_of_a_secret(Some(fill)).await;
}

async fn checks_what_is_left_of_a_secret(then: Option<Step>) {
    let (service, port) = (journaling_service().await, serve().await);
    let (mut owner, mut agent, session) = journaling(&service).await;
    let page = format!("http://a.localhost:{port}/short");
    let tab = agent.open_tab(Some(&page)).await.unwrap();
    press(&mut agent, &tab, "Drop").await.unwrap();
    shows(&mut agent, &tab, "Gone").await;
    let that = Condition::Text("Key my-[secret]-data-key".into());
    let steps = [Step::Assert { that }].into_iter().chain(then);
    let event = journaled(&mut owner, &mut agent, &session, &tab, steps).await;
    assert!(event.contains("[secret]"), "{event}");
    assert!(!event.contains("-key"), "{event}");
}

/// Each of its reads hides another password, and only the last has the text.
#[tokio::test]
async fn the_journal_keeps_the_text_of_a_wait_while_a_password_changes() {
    let (service, port) = (journaling_service().await, serve().await);
    let (mut owner, mut agent, session) = journaling(&service).await;
    let page = format!("http://a.localhost:{port}/typing");
    let tab = agent.open_tab(Some(&page)).await.unwrap();
    let wait = Step::Wait {
        until: Condition::Text("Ready".into()),
        timeout_ms: Some(30_000),
    };
    let event = journaled(&mut owner, &mut agent, &session, &tab, [wait]).await;
    assert!(event.contains("Ready"), "{event}");
}

/// The journal's event of a workflow with these steps and the secret
/// `my-ab-data-key`.
async fn journaled(
    owner: &mut Client,
    agent: &mut Client,
    session: &str,
    tab: &Tab,
    steps: impl IntoIterator<Item = Step>,
) -> String {
    let secrets = [("s".into(), SecretValue("my-ab-data-key".into()))].into();
    let report = agent.automation();
    let report = report.workflow_with_secrets(tab, steps, secrets).await;
    assert_eq!(report.unwrap().failed, None);
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        assert!(Instant::now() < deadline, "the journal never caught up");
        let shown = owner.automation().journal_show(session, None).await;
        let mut events = shown.unwrap().0.into_iter();
        if let Some(event) = events.find(|e| e.op == "workflow") {
            return format!("{event:?}");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A reload that runs into its timeout names no address, a navigation does.
#[tokio::test]
async fn an_error_hides_a_password_in_the_address_of_a_slow_load() {
    let (service, port) = (Service::start().await, serve().await);
    let reloads = async {
        let agent = &mut service.workspace().await;
        let tab = telling(agent, port).await;
        press(agent, &tab, "Hold").await.unwrap();
        shows(agent, &tab, "Held").await;
        agent.reload(&tab).await.unwrap_err()
    };
    let navigates = async {
        let agent = &mut service.workspace().await;
        let tab = telling(agent, port).await;
        let url = format!("http://a.localhost:{port}/held?q={PASSWORD}&now");
        agent.navigate(&tab, &url).await.unwrap_err()
    };
    let (reload, load) = tokio::join!(reloads, navigates);
    for error in [&reload, &load] {
        assert_eq!(error.code(), Some(ErrorCode::Timeout), "{error}");
        assert!(!error.to_string().contains(PASSWORD), "{error}");
    }
    let address = format!("load of http://a.localhost:{port}/held?q=[secret]&now");
    assert!(load.to_string().contains(&address), "{load}");
}

/// A reload names its address when the page's certificate is refused. The
/// value is a short one, which counts where it is all of a parameter.
#[tokio::test]
async fn an_error_hides_a_password_in_the_address_of_a_reload_that_fails() {
    let (service, port, secure) = (Service::start().await, serve().await, https::serve().await);
    let agent = &mut private(&service).await;
    let tab = telling_of(agent, port, "482").await;
    // With no host left Chromium would show its own error page instead.
    for host in ["localhost", "127.0.0.1"] {
        let hosts = agent.automation().add_certificate_host(host).await;
        hosts.unwrap();
    }
    let page = format!("https://localhost:{secure}/?q=");
    agent.navigate(&tab, &format!("{page}482")).await.unwrap();
    let hosts = agent.automation();
    let hosts = hosts.remove_certificate_hosts(Some("localhost")).await;
    hosts.unwrap();
    let error = agent.reload(&tab).await.unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::NavigationFailed), "{error}");
    let shown = format!("{page}[secret]: net::ERR_CERT");
    assert!(error.to_string().contains(&shown), "{error}");
}

/// What a call and a workflow's steps say of an address that fails to load,
/// with the password in it that the tab's field holds.
async fn failed_loads(agent: &mut Client, port: u16) -> [String; 3] {
    let tab = telling(agent, port).await;
    // Chromium refuses this port at once.
    let url = format!("http://127.0.0.1:1/?q={PASSWORD}");
    let error = agent.navigate(&tab, &url).await.unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::NavigationFailed), "{error}");
    let go = |optional| WorkflowStep {
        step: Step::Navigate { url: url.clone() },
        optional,
    };
    let report = agent.automation().workflow(&tab, [go(true), go(false)]);
    let report = report.await.unwrap();
    let step = |failed: &FailedStep| failed.error.message.clone();
    let failed = report.failed.as_ref().map(step).unwrap();
    [error.to_string(), step(&report.skipped[0]), failed]
}

#[tokio::test]
async fn an_error_hides_a_password_in_an_address_that_fails_to_load() {
    let (service, port) = (Service::start().await, serve().await);
    let agent = &mut service.workspace().await;
    for error in failed_loads(agent, port).await {
        assert!(error.contains("http://127.0.0.1:1/?q=[secret]"), "{error}");
        assert!(
            error.contains("ERR_") && !error.contains(PASSWORD),
            "{error}"
        );
    }
    let mut owner = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let options = WorkspaceOptions::new(WorkspaceEngine::Chromium).show_revealed_passwords();
    let grant = owner.create_workspace_on(options).await.unwrap();
    let agent = &mut Client::connect(&service.socket, &grant.token)
        .await
        .unwrap();
    for error in failed_loads(agent, port).await {
        assert!(error.contains("/?q=Hunter22"), "{error}");
    }
}

/// What to hide in the error is not known any more, so none of the page's
/// text is in it.
#[tokio::test]
async fn an_error_of_a_tab_that_closed_says_so_and_not_its_address() {
    let (service, port) = (Service::start().await, serve().await);
    let grant = (Client::connect(&service.socket, &service.owner_token()).await)
        .unwrap()
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium))
        .await
        .unwrap();
    let mut clients = Vec::new();
    for _ in 0..2 {
        let client = Client::connect(&service.socket, &grant.token).await;
        clients.push(client.unwrap());
    }
    let [agent, other] = &mut clients[..] else {
        unreachable!("two clients")
    };
    let tab = telling(agent, port).await;
    // Takes the load that the tab closes in, and never answers it.
    let held = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/?q={PASSWORD}", held.local_addr().unwrap());
    // It fails before the tab closes, and says why.
    let wrong = WorkflowStep {
        step: Step::Press {
            target: None,
            key: "NotAKey".into(),
        },
        optional: true,
    };
    let refused = WorkflowStep {
        step: Step::Navigate {
            url: format!("http://127.0.0.1:1/?q={PASSWORD}-key"),
        },
        optional: true,
    };
    let steps = [wrong, refused, Step::Navigate { url }.into()];
    let secrets = [("s".into(), SecretValue(format!("{PASSWORD}-key")))].into();
    let running = agent.automation();
    let running = running.workflow_with_secrets(&tab, steps, secrets);
    let (report, closed) = tokio::join!(running, async {
        // The steps before that load are over.
        let _loading = held.accept().await.unwrap();
        other.close_tab(&tab).await
    });
    closed.unwrap();
    let report = report.unwrap();
    let skipped = &report.skipped[0].error.message;
    assert!(skipped.contains("NotAKey"), "{skipped}");
    // The secret holds the password, and is hidden whole.
    let skipped = &report.skipped[1].error.message;
    assert!(skipped.contains("/?q=[secret]: net::ERR_"), "{skipped}");
    let error = report.failed.unwrap().error;
    assert!(error.message.contains("closed"), "{error:?}");
    assert!(!error.message.contains(PASSWORD), "{error:?}");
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

/// `tab_info`, once it contains `what`. It reads no field, as a snapshot does.
async fn informs(agent: &mut Client, tab: &Tab, what: &str) -> String {
    for _ in 0..200 {
        let info = agent.tab_info(tab).await.unwrap();
        let info = format!("{} {}", info.url, info.title.text);
        if info.contains(what) {
            return info;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the tab never said {what}");
}

/// #810: no call reads the page or acts on it before the replies.
#[tokio::test]
async fn replies_about_a_tab_hide_a_password_that_nobody_typed() {
    let (service, port) = (Service::start().await, serve().await);
    let agent = &mut service.workspace().await;
    for came in ["parsed", "emptied", "added", "shadow", "set", "restored"] {
        let page = format!("http://a.localhost:{port}/came/{came}");
        let tab = agent.open_tab(Some(&page)).await.unwrap();
        let info = informs(agent, &tab, " T ").await;
        assert_eq!(info, format!("{page}?p=[secret] T [secret]"));
        let listed = format!("{:?}", agent.list_tabs().await.unwrap());
        assert!(
            listed.contains("?p=[secret]") && !listed.contains(PASSWORD),
            "{listed}"
        );
        // In another tab, that no other call has asked about.
        let other = agent.open_tab(Some(&page)).await.unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
        let url = format!("http://127.0.0.1:1/?q={PASSWORD}");
        let error = agent.navigate(&other, &url).await.unwrap_err().to_string();
        assert!(error.contains("127.0.0.1:1/?q=[secret]"), "{came}: {error}");
        agent.close_tab(&other).await.unwrap();
        // Typing on in the field does not forget what it came with.
        for key in ["Tab", "End", "x"] {
            agent.press(&tab, None, key).await.unwrap();
        }
        let text = agent.snapshot(&tab).await.unwrap().content.text;
        assert!(!text.contains(PASSWORD), "{text}");
        let info = informs(agent, &tab, " T ").await;
        assert_eq!(info, format!("{page}?p=[secret] T [secret]"));
        agent.close_tab(&tab).await.unwrap();
    }
}

/// #673: the keyboard focuses the field, so no pointer event comes first.
#[tokio::test]
async fn a_field_that_its_focus_handler_shows_as_text_hides_its_password() {
    let (service, port) = (Service::start().await, serve().await);
    let agent = &mut service.workspace().await;
    let page = format!("http://a.localhost:{port}/focused");
    let tab = agent.open_tab(Some(&page)).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let console = agent.inspect().console(&tab, None).await.unwrap();
        if format!("{console:?}").contains("filled") {
            break;
        }
        assert!(Instant::now() < deadline, "the page never filled its field");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    agent.press(&tab, None, "Tab").await.unwrap();
    let info = informs(agent, &tab, "?p=").await;
    assert_eq!(info, format!("{page}?p=[secret] Login"));
}

#[tokio::test]
async fn a_field_that_was_in_a_frame_and_out_of_the_page_hides_its_password() {
    let (service, port) = (Service::start().await, serve().await);
    let agent = &mut service.workspace().await;
    let page = format!("http://a.localhost:{port}/moved");
    let tab = agent.open_tab(Some(&page)).await.unwrap();
    let text = shows(agent, &tab, "Ready").await;
    let field = ref_of(&text, "textbox \"Code\"");
    agent.fill(&tab, &field, PASSWORD).await.unwrap();
    press(agent, &tab, "Show").await.unwrap();
    let info = informs(agent, &tab, " T ").await;
    assert_eq!(info, format!("{page} T [secret]"));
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

/// Clicks the button `name` of the page as it is now.
async fn press(agent: &mut Client, tab: &Tab, name: &str) -> Result<(), clast_browser_sdk::Error> {
    let text = agent.snapshot(tab).await.unwrap().content.text;
    let button = ref_of(&text, &format!("\"{name}\""));
    agent.click(tab, &button).await
}

/// `/telling` with the password typed.
async fn telling(agent: &mut Client, port: u16) -> Tab {
    telling_of(agent, port, PASSWORD).await
}

async fn telling_of(agent: &mut Client, port: u16, password: &str) -> Tab {
    let page = format!("http://a.localhost:{port}/telling");
    let tab = agent.open_tab(Some(&page)).await.unwrap();
    let text = agent.snapshot(&tab).await.unwrap().content.text;
    let field = ref_of(&text, "textbox \"Code\"");
    agent.fill(&tab, &field, password).await.unwrap();
    tab
}

#[tokio::test]
async fn a_dialog_hides_a_password_in_its_reply_and_in_a_refusal() {
    let (service, port) = (Service::start().await, serve().await);
    let agent = &mut service.workspace().await;
    let tab = telling(agent, port).await;
    let alert = opened(press(agent, &tab, "Tell").await);
    assert_eq!(alert.message.text, "Your code is [secret]");
    let refused = agent.reload(&tab).await.unwrap_err().to_string();
    assert!(refused.contains("Your code is [secret]"), "{refused}");
    agent.answer_dialog(&tab, true, None).await.unwrap();

    let prompt = opened(press(agent, &tab, "Ask").await);
    assert_eq!(prompt.message.text, "Again: [secret]");
    assert_eq!(prompt.default_prompt.unwrap().text, "[secret]");
    let refused = agent.reload(&tab).await.unwrap_err().to_string();
    assert!(!refused.contains(PASSWORD), "{refused}");
    agent.answer_dialog(&tab, false, None).await.unwrap();

    let steps = [Step::Click {
        target: Target::Selector("label + button".into()),
    }];
    let report = agent.automation().workflow(&tab, steps).await.unwrap();
    let failed = report.failed.unwrap();
    assert_eq!(failed.error.code, ErrorCode::DialogOpen);
    assert!(
        failed.error.message.contains("Your code is [secret]"),
        "{failed:?}"
    );
}

#[tokio::test]
async fn the_persons_window_shows_a_dialog_as_it_is() {
    let (service, port) = (Service::start().await, serve().await);
    let mut owner = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let (mut agent, session) = agent_session(&mut owner, &service).await;
    let tab = telling(&mut agent, port).await;
    let shown = opened(press(&mut agent, &tab, "Tell").await);
    assert_eq!(shown.message.text, "Your code is [secret]");
    let watched = owner.browser().watched_dialog(&session, &tab).await;
    let dialog = watched.unwrap().dialog.unwrap().dialog;
    assert_eq!(dialog.message.text, "Your code is Hunter22");
}

#[tokio::test]
async fn a_dialogs_origin_hides_a_password() {
    let (service, port) = (Service::start().await, serve().await);
    let agent = &mut service.workspace().await;
    let page = format!("http://hunter22.localhost:{port}/telling");
    let tab = agent.open_tab(Some(&page)).await.unwrap();
    let text = agent.snapshot(&tab).await.unwrap().content.text;
    let field = ref_of(&text, "textbox \"Code\"");
    agent.fill(&tab, &field, PASSWORD).await.unwrap();
    let prompt = opened(press(agent, &tab, "Ask").await);
    let origin = format!("http://[secret].localhost:{port}");
    assert_eq!(prompt.message.origin, origin);
    assert_eq!(prompt.default_prompt.unwrap().origin, origin);
}

/// Also what is typed after the page opened it: the page can send the tab to
/// another address then.
#[tokio::test]
async fn a_tab_the_page_opened_hides_its_openers_password() {
    let (service, port) = (Service::start().await, serve().await);
    let agent = &mut service.workspace().await;
    let page = format!("http://a.localhost:{port}/telling");
    let tab = agent.open_tab(Some(&page)).await.unwrap();
    press(agent, &tab, "Early").await.unwrap();
    let other = async |agent: &mut Client, ends: &str| {
        for _ in 0..200 {
            let tabs = agent.list_tabs().await.unwrap();
            if let Some(found) = tabs.into_iter().find(|t| t.url.ends_with(ends)) {
                return found;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("no tab shows {ends}");
    };
    let early = other(agent, "/next?early").await;
    let text = agent.snapshot(&tab).await.unwrap().content.text;
    let field = ref_of(&text, "textbox \"Code\"");
    agent.fill(&tab, &field, PASSWORD).await.unwrap();
    press(agent, &tab, "Open").await.unwrap();
    let opened = other(agent, "/next?opened").await;
    assert_eq!(opened.tab, early.tab);
    let hidden = format!("http://[secret].localhost:{port}/next?opened");
    assert_eq!(opened.url, hidden);
    // The page that opened it is gone, and what it held is not.
    agent.close_tab(&tab).await.unwrap();
    shows(agent, &opened.tab, "Go on").await;
    let snapshot = agent.snapshot(&opened.tab).await.unwrap();
    assert_eq!(snapshot.url, hidden);
    assert!(
        snapshot.content.text.contains("[secret]-key"),
        "{}",
        snapshot.content.text
    );
}

#[tokio::test]
async fn a_tab_whose_opener_closed_at_once_hides_its_password() {
    let (service, port) = (Service::start().await, serve().await);
    let agent = &mut service.workspace().await;
    let tab = telling(agent, port).await;
    // The tab can be gone before the click answers.
    let _ = press(agent, &tab, "Leave").await;
    let hidden = format!("http://[secret].localhost:{port}/next?left");
    for _ in 0..200 {
        let tabs = agent.list_tabs().await.unwrap();
        assert!(tabs.iter().all(|t| !t.url.contains("hunter22")), "{tabs:?}");
        // The opener can still be there for a moment.
        if tabs.iter().any(|t| t.url == hidden) && tabs.iter().all(|t| t.tab != tab) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the opener never gave way to the tab");
}

#[tokio::test]
async fn a_trace_hides_a_password_in_the_addresses_of_its_work() {
    let (service, port) = (Service::start().await, serve().await);
    let agent = &mut service.workspace().await;
    let tab = telling(agent, port).await;
    press(agent, &tab, "Go").await.unwrap();
    let text = shows(agent, &tab, "\"Work\"").await;
    agent.recording().chromium_trace_start(&tab).await.unwrap();
    let work = ref_of(&text, "button \"Work\"");
    agent.click(&tab, &work).await.unwrap();
    shows(agent, &tab, "Worked").await;
    let summary = agent.recording().chromium_trace_stop(&tab).await.unwrap();
    let shown = format!("{summary:?}");
    let url = format!("http://a.localhost:{port}/working?q=[secret]");
    assert!(
        (summary.long_tasks.iter()).any(|t| t.url.as_deref() == Some(&*url)),
        "{shown}"
    );
    assert!(!shown.contains(PASSWORD), "{shown}");
}

/// A tab of the same site shares its process, and typed the password itself.
#[tokio::test]
async fn a_trace_hides_a_password_of_another_tab_of_its_site() {
    let (service, port) = (Service::start().await, serve().await);
    let agent = &mut service.workspace().await;
    let page = format!("http://a.localhost:{port}/telling");
    let traced = agent.open_tab(Some(&page)).await.unwrap();
    press(agent, &traced, "Twin").await.unwrap();
    let twin = loop {
        let tabs = agent.list_tabs().await.unwrap();
        if let Some(twin) = tabs.into_iter().find(|t| t.tab != traced && t.url == page) {
            break twin.tab;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let text = shows(agent, &twin, "\"Code\"").await;
    let field = ref_of(&text, "textbox \"Code\"");
    agent.fill(&twin, &field, PASSWORD).await.unwrap();
    press(agent, &twin, "Go").await.unwrap();
    let text = shows(agent, &twin, "\"Work\"").await;
    let work = ref_of(&text, "button \"Work\"");
    (agent.recording().chromium_trace_start(&traced).await).unwrap();
    agent.click(&twin, &work).await.unwrap();
    shows(agent, &twin, "Worked").await;
    // Its work stays in the trace, which a stop on another tab does not end.
    agent.close_tab(&twin).await.unwrap();
    let other = agent.open_tab(None).await.unwrap();
    let start = agent.recording().chromium_trace_start(&other).await;
    assert_eq!(start.unwrap_err().code(), Some(ErrorCode::Busy));
    (agent.recording().chromium_trace_stop(&other).await).unwrap_err();
    let summary = agent.recording().chromium_trace_stop(&traced).await;
    let shown = format!("{:?}", summary.unwrap());
    assert!(shown.contains("/working?q=[secret]"), "{shown}");
    assert!(!shown.contains(PASSWORD), "{shown}");
}

/// The person's app reads the same note with the page's own address.
#[tokio::test]
async fn notes_and_anchors_hide_a_password_in_addresses_and_still_find_their_element() {
    let (service, port) = (Service::start().await, serve().await);
    let mut owner = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let options = WorkspaceOptions::new(WorkspaceEngine::Chromium);
    let grant = owner.create_workspace_on(options).await.unwrap();
    let connect = async |token: &str| Client::connect(&service.socket, token).await.unwrap();
    let agent = &mut connect(&grant.token).await;
    let person = &mut connect(&grant.host_token).await;
    let mut events = connect(&grant.token).await.subscribe().await.unwrap();
    let tab = copied(agent, port).await;
    let shown = format!("http://a.localhost:{port}/extra/[secret]?q=[secret]");
    let real = shown.replace("[secret]", PASSWORD);

    agent.pick_start(&tab).await.unwrap();
    press(agent, &tab, "Show").await.unwrap();
    let Event::Picked {
        r#ref, revision, ..
    } = pick_result(&mut events, &tab.0).await
    else {
        panic!("the click did not pick");
    };
    let anchor = agent.anchors().picked(&tab, &r#ref).await.unwrap();
    let saved = serde_json::to_string(&anchor).unwrap();
    assert!(
        !saved.contains(PASSWORD) && saved.contains("[secret]"),
        "{saved}"
    );
    let found = agent.anchors().lookup(&tab, &anchor).await.unwrap();
    assert!(
        matches!(&found, AnchorLookup::Found { r#ref: there, .. } if *there == r#ref),
        "{found:?}"
    );

    let note = agent
        .notes()
        .create_note(&tab, &r#ref, revision, "Check it", false)
        .await
        .unwrap();
    assert_eq!(note.url, shown);
    let sent = agent.notes().send_notes().await.unwrap();
    assert_eq!(sent[0].url, shown);
    let request = sent[0].request_revision.unwrap();
    let listed = agent.notes().list_notes(false).await.unwrap();
    assert_eq!(listed[0].url, shown);
    let listed = person.notes().list_notes(false).await.unwrap();
    assert_eq!(listed[0].url, real);
    agent
        .notes()
        .acknowledge_note_at(&note.note, request)
        .await
        .unwrap();
    let answered = agent
        .notes()
        .answer_note_at(&note.note, request, "Done")
        .await
        .unwrap();
    assert_eq!(answered.answer.unwrap().url, shown);
    let listed = person.notes().list_notes(false).await.unwrap();
    assert_eq!(listed[0].answer.as_ref().unwrap().url, real);

    // What a reply is about reads the same way.
    let picked = person
        .notes()
        .pick_for_note(&note.note, &tab, &r#ref, revision);
    let picked = picked.await.unwrap();
    assert_eq!(picked.url, real);
    let reply = person
        .notes()
        .reply_note_on(&note.note, request, "And this", Some(picked.pick));
    let request = reply.await.unwrap().request_revision.unwrap();
    let listed = agent.notes().list_notes(false).await.unwrap();
    let listed = listed[0].pick.as_ref().unwrap();
    assert_eq!(listed.url, shown);
    assert!(!format!("{listed:?}").contains(PASSWORD), "{listed:?}");
    agent
        .notes()
        .acknowledge_note_at(&note.note, request)
        .await
        .unwrap();

    // The same page for another value it held reads the same, and is not it.
    let text = agent.snapshot(&tab).await.unwrap().content.text;
    let field = ref_of(&text, "textbox \"Code\"");
    agent.fill(&tab, &field, "Other333").await.unwrap();
    press(agent, &tab, "Show").await.unwrap();
    let there = agent.tab_info(&tab).await.unwrap().url;
    assert_eq!(there, format!("{shown}#[secret]"));
    let other = agent.anchors().lookup(&tab, &anchor).await.unwrap();
    assert_eq!(other, AnchorLookup::OtherPage { url: there });

    let leave = agent.snapshot(&tab).await.unwrap().content.text;
    let leave = ref_of(&leave, "link \"Leave\"");
    agent.click(&tab, &leave).await.unwrap();
    shows(agent, &tab, "\"Self\"").await;
    let host = format!("http://[secret].localhost:{port}/untitled");
    let gone = agent.anchors().lookup(&tab, &anchor).await.unwrap();
    assert_eq!(gone, AnchorLookup::OtherPage { url: host.clone() });
    let refused = agent
        .notes()
        .answer_note_at(&note.note, request, "Again")
        .await;
    let refused = refused.unwrap_err();
    assert_eq!(refused.code(), Some(ErrorCode::WrongPage), "{refused}");
    let refused = refused.to_string();
    assert!(
        refused.contains(&shown) && refused.contains(&host),
        "{refused}"
    );

    // What the tab held goes with it, and the note stays.
    agent.close_tab(&tab).await.unwrap();
    let kept = agent.notes().list_notes(false).await.unwrap();
    let kept = format!("{kept:?}");
    assert!(!kept.to_lowercase().contains("hunter22"), "{kept}");
}

/// Fills the field of `/labelled`, and picks the button this adds. Answers its
/// ref, and its anchor as JSON.
async fn labelled(
    agent: &mut Client,
    events: &mut Subscription,
    tab: &Tab,
    password: &str,
) -> (String, ElementAnchor, String) {
    let text = agent.snapshot(tab).await.unwrap().content.text;
    let field = ref_of(&text, "textbox \"Code\"");
    agent.fill(tab, &field, password).await.unwrap();
    press(agent, tab, "Show").await.unwrap();
    let text = agent.snapshot(tab).await.unwrap().content.text;
    let added = text.rfind("button \"Copy ").unwrap();
    agent.pick_start(tab).await.unwrap();
    let button = ref_of(&text[added..], "button \"Copy ");
    agent.click(tab, &button).await.unwrap();
    let Event::Picked { r#ref, .. } = pick_result(events, &tab.0).await else {
        panic!("the click did not pick");
    };
    let anchor = agent.anchors().picked(tab, &r#ref).await.unwrap();
    let saved = serde_json::to_string(&anchor).unwrap();
    (r#ref, anchor, saved)
}

/// Picks the menu of `/menu`, and answers its note's element as `agent`
/// reads it.
async fn menu_note(agent: &mut Client, events: &mut Subscription, tab: &Tab) -> String {
    let text = agent.snapshot(tab).await.unwrap().content.text;
    assert!(text.contains("- menu \"Options"), "{text}");
    agent.pick_start(tab).await.unwrap();
    // The menu fills the link, and a click hits the innermost element.
    let link = ref_of(&text, "link \"");
    agent.click(tab, &link).await.unwrap();
    let Event::Picked {
        r#ref, revision, ..
    } = pick_result(events, &tab.0).await
    else {
        panic!("the click did not pick");
    };
    assert_ne!(r#ref, link);
    let note = agent
        .notes()
        .create_note(tab, &r#ref, revision, "Check it", false);
    note.await.unwrap().element.text
}

#[tokio::test]
async fn a_note_names_a_picked_menu_as_the_snapshot_does_without_a_password() {
    let (service, port) = (Service::start().await, serve().await);
    let (mut agent, mut events) = service.subscribed().await;
    let agent = &mut agent;
    let page = format!("http://a.localhost:{port}/menu");
    let tab = agent.open_tab(Some(&page)).await.unwrap();
    let element = menu_note(agent, &mut events, &tab).await;
    assert_eq!(element, r#"menu "Options""#);

    let text = agent.snapshot(&tab).await.unwrap().content.text;
    let field = ref_of(&text, "textbox \"Code\"");
    agent.fill(&tab, &field, PASSWORD).await.unwrap();
    press(agent, &tab, "Show").await.unwrap();
    shows(agent, &tab, "Shown").await;
    let element = menu_note(agent, &mut events, &tab).await;
    assert_eq!(element, r#"menu "Options [secret]""#);
    let listed = format!("{:?}", agent.notes().list_notes(true).await.unwrap());
    assert!(listed.contains("[secret]"), "{listed}");
    assert!(!listed.contains(PASSWORD), "{listed}");
}

/// Both read the same once their passwords are hidden, and are told apart.
#[tokio::test]
async fn an_anchor_hides_a_password_in_the_text_that_finds_its_element() {
    let (service, port) = (Service::start().await, serve().await);
    let (mut agent, mut events) = service.subscribed().await;
    let agent = &mut agent;
    let page = format!("http://a.localhost:{port}/labelled");
    let tab = agent.open_tab(Some(&page)).await.unwrap();
    let first = labelled(agent, &mut events, &tab, PASSWORD).await;
    let second = labelled(agent, &mut events, &tab, "Other333").await;
    for (_, _, saved) in [&first, &second] {
        for part in ["For [secret]", "Copy [secret]", "x [secret]"] {
            assert!(saved.contains(part), "{part}: {saved}");
        }
        assert!(
            !saved.contains("Hunt") && !saved.contains("Othe"),
            "{saved}"
        );
    }
    for (r#ref, anchor, _) in [&first, &second] {
        let found = agent.anchors().lookup(&tab, anchor).await.unwrap();
        assert!(
            matches!(&found, AnchorLookup::Found { r#ref: there, .. } if there == r#ref),
            "{found:?}"
        );
    }
}

#[tokio::test]
async fn a_session_that_shows_revealed_passwords_shows_them_in_dialogs_notes_and_anchors() {
    let (service, port) = (Service::start().await, serve().await);
    let mut owner = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let options = WorkspaceOptions::new(WorkspaceEngine::Chromium).show_revealed_passwords();
    let grant = owner.create_workspace_on(options).await.unwrap();
    let agent = &mut Client::connect(&service.socket, &grant.token)
        .await
        .unwrap();
    let tab = telling(agent, port).await;
    let alert = opened(press(agent, &tab, "Tell").await);
    assert_eq!(alert.message.text, "Your code is Hunter22");
    let refused = agent.reload(&tab).await.unwrap_err().to_string();
    assert!(refused.contains("Your code is Hunter22"), "{refused}");

    let tab = copied(agent, port).await;
    let snapshot = agent.snapshot(&tab).await.unwrap();
    let button = ref_of(&snapshot.content.text, "button \"Show\"");
    let note = agent
        .notes()
        .create_note(&tab, &button, snapshot.revision, "Check it", false)
        .await
        .unwrap();
    assert!(note.url.contains("?q=Hunter22"), "{note:?}");

    let page = format!("http://a.localhost:{port}/labelled");
    let tab = agent.open_tab(Some(&page)).await.unwrap();
    let client = Client::connect(&service.socket, &grant.token).await;
    let mut events = client.unwrap().subscribe().await.unwrap();
    let (_, anchor, saved) = labelled(agent, &mut events, &tab, PASSWORD).await;
    assert!(saved.contains("Copy Hunter22"), "{saved}");
    let found = agent.anchors().lookup(&tab, &anchor).await.unwrap();
    assert!(matches!(found, AnchorLookup::Found { .. }), "{found:?}");
}

/// Of the page's site, which takes over the window of the tab's empty first
/// document, and of another one.
#[tokio::test]
async fn the_first_page_of_an_opened_tab_hides_its_password() {
    let (service, port) = (Service::start().await, serve().await);
    let (mut agent, mut events) = service.subscribed().await;
    let agent = &mut agent;
    let page = format!("http://a.localhost:{port}/telling");
    let tab = agent.open_tab(Some(&page)).await.unwrap();
    for (button, host) in [("Twin", "a"), ("Stranger", "b")] {
        press(agent, &tab, button).await.unwrap();
        let url = format!("http://{host}.localhost:{port}/telling");
        let opened = loop {
            let mut tabs = agent.list_tabs().await.unwrap().into_iter();
            if let Some(opened) = tabs.find(|t| t.tab != tab && t.url == url) {
                break opened.tab;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        let text = shows(agent, &opened, "\"Code\"").await;
        let field = ref_of(&text, "textbox \"Code\"");
        agent.fill(&opened, &field, PASSWORD).await.unwrap();
        press(agent, &opened, "Name").await.unwrap();
        // A script in the page tells of the title: events show it as it is.
        let named = |e: &Event| matches!(e, Event::TitleChanged { tab, title, .. } if *tab == opened.0 && title.text == "T Hunter22");
        events_until(&mut events, named).await;
        let info = agent.tab_info(&opened).await.unwrap();
        assert_eq!(info.title.text, "T [secret]", "{host}");
        press(agent, &opened, "Go").await.unwrap();
        shows(agent, &opened, "\"Work\"").await;
        let info = agent.tab_info(&opened).await.unwrap();
        assert!(info.url.ends_with("/working?q=[secret]"), "{}", info.url);
        agent.close_tab(&opened).await.unwrap();
    }
}
