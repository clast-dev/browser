//! #663: a person takes a tab from the agents and hands it back, over the
//! socket with the fake engine. The person holds the workspace's host
//! token and the agent its workspace token, on separate connections.

use std::sync::Arc;
use std::time::{Duration, Instant};

use clast_browser_engine::DynEngine;
use clast_browser_engine_fake::{FAKE_BLOCKING_URL, FakeEngine};
use clast_browser_sdk::{
    Client, ErrorCode, Event, MultiplexReply, Op, ReceiptState, Reply, Step, Subscription, Tab,
};
use clast_browser_service::Service;
use serde_json::json;

struct Shared {
    service: Arc<Service>,
    person: Client,
    agent: Client,
    events: Subscription,
    tab: Tab,
    socket: std::path::PathBuf,
    token: String,
    owner: String,
    session: String,
    dir: tempfile::TempDir,
}

/// A workspace with one open tab, reached by a person, an agent and an
/// event subscriber.
async fn shared() -> Shared {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("browser.sock");
    let listener = clast_browser_os::local::Listener::bind(&socket).unwrap();
    let config = clast_browser_service::Config {
        files_dir: dir.path().join("files"),
        max_loaded_tabs: None,
        relaunch: Some(Box::new(|| {
            Box::pin(async { Ok(DynEngine::new(FakeEngine)) })
        })),
        settings: Vec::new(),
    };
    let (service, owner) = Service::with_config(FakeEngine, config);
    tokio::spawn(service.clone().serve(listener));
    let grant = Client::connect(&socket, &owner)
        .await
        .unwrap()
        .create_workspace()
        .await
        .unwrap();
    let connect = || Client::connect(&socket, &grant.token);
    let events = connect().await.unwrap().subscribe().await.unwrap();
    let mut agent = connect().await.unwrap();
    let tab = agent.open_tab(Some("http://fixture.test/a")).await.unwrap();
    Shared {
        service,
        // Only the host token takes tabs over (#814).
        person: Client::connect(&socket, &grant.host_token).await.unwrap(),
        agent,
        events,
        tab,
        socket,
        token: grant.token,
        owner,
        session: grant.workspace,
        dir,
    }
}

fn steps(json: serde_json::Value) -> Vec<Step> {
    serde_json::from_value(json).unwrap()
}

/// The next lease event, skipping page events.
async fn lease_event(events: &mut Subscription) -> Event {
    loop {
        let event = tokio::time::timeout(Duration::from_secs(5), events.next())
            .await
            .expect("an event in time")
            .unwrap()
            .expect("the stream is open");
        if matches!(event, Event::TakenOver { .. } | Event::HandedBack { .. }) {
            return event;
        }
    }
}

fn under_control<T: std::fmt::Debug>(result: clast_browser_sdk::Result<T>) {
    let err = result.expect_err("a mutation ran on a taken-over tab");
    assert_eq!(err.code(), Some(ErrorCode::UnderHumanControl), "{err}");
}

/// Waits until the service runs the change sent with `action`.
async fn until_running(client: &mut Client, action: &str) {
    let running = async {
        while client.automation().receipt(action).await.unwrap().state != ReceiptState::Running {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(5), running)
        .await
        .unwrap_or_else(|_| panic!("{action} never ran"));
}

#[tokio::test]
async fn a_takeover_blocks_other_clients_mutations_but_not_reads() {
    let Shared {
        mut person,
        mut agent,
        mut events,
        tab,
        ..
    } = shared().await;

    person.browser().take_over(&tab).await.unwrap();
    person.browser().take_over(&tab).await.unwrap();
    let taken = Event::TakenOver { tab: tab.0.clone() };
    assert_eq!(lease_event(&mut events).await, taken);

    under_control(agent.navigate(&tab, "http://fixture.test/b").await);
    under_control(agent.back(&tab).await);
    under_control(agent.forward(&tab).await);
    under_control(agent.reload(&tab).await);
    under_control(agent.stop(&tab).await);
    under_control(agent.close_tab(&tab).await);
    let refused = agent.browser().take_over(&tab).await.unwrap_err();
    assert_eq!(refused.code(), Some(ErrorCode::Forbidden), "{refused}");
    under_control(agent.browser().hand_back(&tab).await);

    // The fake engine has no input, so clicks and types are checked as
    // workflow steps; the lease comes before the step's capability.
    for step in [
        json!({ "step": "click", "ref": "e1" }),
        json!({ "step": "type", "ref": "e1", "text": "hi" }),
        json!({ "step": "assert", "text": "Fake" }),
    ] {
        let report = agent
            .automation()
            .workflow(&tab, steps(json!([step])))
            .await
            .unwrap();
        assert_eq!(report.passed, 0);
        let failed = report.failed.expect("the workflow stopped");
        assert_eq!(failed.step, 1);
        assert_eq!(failed.error.code, ErrorCode::UnderHumanControl);
    }

    // Reads still work, and the person drives the tab.
    assert_eq!(
        agent.snapshot(&tab).await.unwrap().url,
        "http://fixture.test/a"
    );
    assert_eq!(agent.list_tabs().await.unwrap().len(), 1);
    person
        .navigate(&tab, "http://fixture.test/b")
        .await
        .unwrap();
    assert_eq!(
        agent.tab_info(&tab).await.unwrap().url,
        "http://fixture.test/b"
    );
}

#[tokio::test]
async fn a_running_workflow_stops_at_its_next_step_and_names_it() {
    let Shared {
        mut person,
        mut agent,
        tab,
        ..
    } = shared().await;

    let started = Instant::now();
    let workflow = tokio::spawn({
        let tab = tab.clone();
        async move {
            let steps = steps(json!([
                { "step": "assert", "text": "Fake page" },
                { "step": "wait", "text": "never shown", "timeout_ms": 10000 },
                { "step": "navigate", "url": "http://fixture.test/b" },
            ]));
            agent.automation().workflow(&tab, steps).await.unwrap()
        }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    person.browser().take_over(&tab).await.unwrap();

    let report = workflow.await.unwrap();
    let failed = report.failed.expect("the workflow stopped");
    // Step 2 unless a slow executor started the workflow after the takeover.
    assert!(failed.step <= 2, "{failed:?}");
    assert_eq!(failed.step, report.passed + 1, "the failed step is named");
    assert_eq!(failed.error.code, ErrorCode::UnderHumanControl);
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "it did not wait out"
    );
    assert_eq!(report.url.as_deref(), Some("http://fixture.test/a"));
}

#[tokio::test]
async fn a_hand_back_frees_the_tab_and_stales_earlier_refs() {
    let Shared {
        mut person,
        mut agent,
        mut events,
        tab,
        ..
    } = shared().await;
    let snapshot = agent.snapshot(&tab).await.unwrap();
    assert!(snapshot.content.text.contains("[ref=e1]"));

    person.browser().take_over(&tab).await.unwrap();
    lease_event(&mut events).await;
    person.browser().hand_back(&tab).await.unwrap();
    let back = Event::HandedBack {
        tab: tab.0.clone(),
        disconnected: false,
    };
    assert_eq!(lease_event(&mut events).await, back);
    // A tab nobody holds hands back as a no-op.
    person.browser().hand_back(&tab).await.unwrap();

    let stale = steps(json!([{ "step": "assert", "visible": { "ref": "e1" } }]));
    let report = agent.automation().workflow(&tab, stale).await.unwrap();
    assert_eq!(report.failed.unwrap().error.code, ErrorCode::StaleRef);
    let fresh = agent.snapshot(&tab).await.unwrap();
    assert!(
        fresh.content.text.contains("[ref=e2]"),
        "{}",
        fresh.content.text
    );
    agent.navigate(&tab, "http://fixture.test/b").await.unwrap();
}

#[tokio::test]
async fn a_holder_that_disconnects_hands_its_tabs_back() {
    let Shared {
        mut person,
        mut agent,
        mut events,
        tab,
        ..
    } = shared().await;
    let other = agent.open_tab(None).await.unwrap();
    person.browser().take_over(&tab).await.unwrap();
    person.browser().take_over(&other).await.unwrap();
    lease_event(&mut events).await;
    lease_event(&mut events).await;

    drop(person);
    let mut back = vec![
        lease_event(&mut events).await,
        lease_event(&mut events).await,
    ];
    back.sort_by_key(|e| format!("{e:?}"));
    let handed = |tab: &Tab| Event::HandedBack {
        tab: tab.0.clone(),
        disconnected: true,
    };
    assert_eq!(back, [handed(&tab), handed(&other)]);
    agent.navigate(&tab, "http://fixture.test/b").await.unwrap();
    agent.close_tab(&other).await.unwrap();
}

#[tokio::test]
async fn a_holder_closing_its_tab_ends_the_lease() {
    let Shared {
        mut person,
        mut agent,
        tab,
        ..
    } = shared().await;
    person.browser().take_over(&tab).await.unwrap();
    person.close_tab(&tab).await.unwrap();
    let err = agent
        .navigate(&tab, "http://fixture.test/b")
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::TabClosed), "{err}");
}

/// #501: an agent's change that has not reached the page when the person
/// takes the tab never does, whether it came as a call or as a step.
#[tokio::test]
async fn a_change_that_has_not_started_is_refused_after_a_takeover() {
    let shared = shared().await;
    let mut person = shared.person;
    let changes = [
        "navigate", "back", "forward", "reload", "stop", "close", "step",
    ];
    let mut running = Vec::new();
    for change in changes {
        let mut agent = Client::connect(&shared.socket, &shared.token)
            .await
            .unwrap();
        let url = Some("http://fixture.test/slowstart");
        let tab = agent.open_tab(url).await.unwrap();
        let changed = tab.clone();
        let call = tokio::spawn(async move {
            let tab = changed;
            agent.set_action(change);
            match change {
                "navigate" => agent.navigate(&tab, "http://fixture.test/b").await,
                "back" => agent.back(&tab).await,
                "forward" => agent.forward(&tab).await,
                "reload" => agent.reload(&tab).await,
                "stop" => agent.stop(&tab).await,
                "close" => agent.close_tab(&tab).await,
                _ => {
                    let go = json!([{ "step": "navigate", "url": "http://fixture.test/b" }]);
                    let report = agent.automation().workflow(&tab, steps(go)).await.unwrap();
                    let failed = report.failed.expect("the workflow stopped");
                    assert_eq!(failed.error.code, ErrorCode::UnderHumanControl);
                    return tab;
                }
            }
            .map_or_else(
                |e| {
                    assert_eq!(
                        e.code(),
                        Some(ErrorCode::UnderHumanControl),
                        "{change}: {e}"
                    )
                },
                |()| panic!("{change} ran on a taken-over tab"),
            );
            assert!(
                agent
                    .automation()
                    .receipt(change)
                    .await
                    .unwrap()
                    .before_dispatch
            );
            tab
        });
        tokio::time::sleep(Duration::from_millis(200)).await;
        let before = person.tab_info(&tab).await.unwrap();
        person.browser().take_over(&tab).await.unwrap();
        assert!(!call.is_finished(), "{change} was over before the takeover");
        running.push((change, call, before));
    }
    for (change, call, before) in running {
        let tab = call.await.unwrap();
        let after = person.tab_info(&tab).await.unwrap();
        assert_eq!(
            (after.url, after.revision),
            (before.url, before.revision),
            "{change}"
        );
    }
}

/// #772: an agent's change that waits while a person takes the tab and hands
/// it back does not start: it would end what the person left there.
#[tokio::test]
async fn a_change_that_waits_through_a_takeover_does_not_start_after_the_hand_back() {
    let mut shared = shared().await;
    let mut person = shared.person;
    for change in ["navigate", "stop", "reload", "close"] {
        let mut agent = Client::connect(&shared.socket, &shared.token)
            .await
            .unwrap();
        let url = Some("http://fixture.test/slowstart");
        let tab = agent.open_tab(url).await.unwrap();
        let before = person.tab_info(&tab).await.unwrap();
        let changed = tab.clone();
        agent.set_action(change);
        let call = tokio::spawn(async move {
            let refused = match change {
                "navigate" => agent.navigate(&changed, "http://fixture.test/b").await,
                "stop" => agent.stop(&changed).await,
                "reload" => agent.reload(&changed).await,
                _ => agent.close_tab(&changed).await,
            };
            under_control(refused);
            agent
        });
        until_running(&mut shared.agent, change).await;
        person.browser().take_over(&tab).await.unwrap();
        person.browser().hand_back(&tab).await.unwrap();
        assert!(
            !call.is_finished(),
            "{change} was over before the hand-back"
        );

        let mut agent = call.await.unwrap();
        let after = person.tab_info(&tab).await.unwrap();
        assert_eq!(
            (after.url, after.revision),
            (before.url, before.revision),
            "{change}"
        );
        // A call made after the hand-back runs.
        agent.navigate(&tab, "http://fixture.test/b").await.unwrap();
    }
}

/// #772: also one that waits behind another call of its connection, whether
/// it came before the takeover or during it.
#[tokio::test]
async fn a_change_queued_during_a_takeover_does_not_start_after_the_hand_back() {
    let mut shared = shared().await;
    let url = Some("http://fixture.test/slowstart");
    let tab = shared.agent.open_tab(url).await.unwrap();
    let agent = Client::connect_negotiated(&shared.socket, &shared.token)
        .await
        .unwrap();
    let agent = agent.multiplex().expect("the service supports v4");
    let navigate = |action: &str| {
        let op = Op::Navigate {
            tab: tab.0.clone(),
            url: "http://fixture.test/b".into(),
        };
        agent.request_with_action(op, Some(action.to_owned()))
    };
    let person = async {
        // Read after the two navigations.
        agent.request(Op::ListTabs).await.unwrap().result.unwrap();
        until_running(&mut shared.agent, "first").await;
        shared.person.browser().take_over(&tab).await.unwrap();
        let hand_back = async {
            // Read after the late navigation.
            agent.request(Op::ListTabs).await.unwrap().result.unwrap();
            shared.person.browser().hand_back(&tab).await.unwrap();
            let queued = shared.agent.automation().receipt("queued").await.unwrap();
            assert_eq!(queued.state, ReceiptState::NotFound, "it started already");
        };
        tokio::join!(navigate("late"), hand_back).0
    };
    let calls = tokio::join!(navigate("first"), navigate("queued"), person);
    for refused in [calls.0, calls.1, calls.2] {
        let refused = refused.unwrap().result;
        // #811: that event came before this answer.
        let message = refused.as_ref().unwrap_err().to_string();
        assert!(!message.contains("handed_back"), "{message}");
        under_control(refused);
    }
    assert_eq!(Some(&*shared.person.tab_info(&tab).await.unwrap().url), url);
}

/// #791: a workflow that queues before or during a takeover, an agent's or a
/// saved one, stops at step 1 after the hand-back.
#[tokio::test]
async fn a_workflow_queued_during_a_takeover_stops_at_its_first_step() {
    let mut shared = shared().await;
    let slow = "http://fixture.test/slowstart";
    let next = "http://fixture.test/b";
    let long = json!([{"step": "navigate", "url": slow}, {"step": "navigate", "url": next}]);
    let short = json!([{"step": "navigate", "url": next}]);
    let workflows = shared.dir.path().join("files/workflows");
    std::fs::create_dir_all(&workflows).unwrap();
    for (name, steps) in [("long", &long), ("short", &short)] {
        let source = json!({"session": shared.session, "from": "a", "to": "b"});
        let file = json!({"version": 1, "name": name, "source": source,
                          "variables": [], "secrets": [], "steps": steps});
        std::fs::write(workflows.join(format!("{name}.json")), file.to_string()).unwrap();
    }

    for saved in [false, true] {
        let tab = shared.agent.open_tab(Some("http://fixture.test/a")).await;
        let tab = tab.unwrap();
        let token = if saved { &shared.owner } else { &shared.token };
        let client = Client::connect_negotiated(&shared.socket, token).await;
        let client = client.unwrap();
        let client = client.multiplex().expect("the service supports v4");
        let run = async |name: &str| {
            let op = if saved {
                Op::RunSaved {
                    session: shared.session.clone(),
                    tab: Some(tab.0.clone()),
                    name: name.into(),
                    vars: Default::default(),
                    secrets: Default::default(),
                }
            } else {
                Op::Workflow {
                    tab: tab.0.clone(),
                    steps: steps(if name == "long" { &long } else { &short }.clone())
                        .into_iter()
                        .map(Into::into)
                        .collect(),
                    secrets: Default::default(),
                }
            };
            match client.request(op).await.unwrap().result.unwrap() {
                MultiplexReply::Reply(Reply::Workflow(report)) => report,
                other => panic!("no report: {other:?}"),
            }
        };
        // Read after the workflows sent before it.
        let read = async || client.request(Op::Settings).await.unwrap();
        let person = async {
            read().await;
            // The first workflow runs, and its second step waits.
            let running = async {
                while shared.person.tab_info(&tab).await.unwrap().url != slow {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            };
            tokio::time::timeout(Duration::from_secs(5), running)
                .await
                .expect("the first workflow never ran");
            shared.person.browser().take_over(&tab).await.unwrap();
            let hand_back = async {
                read().await;
                shared.person.browser().hand_back(&tab).await.unwrap();
            };
            tokio::join!(run("short"), hand_back).0
        };
        let (first, queued, late) = tokio::join!(run("long"), run("short"), person);
        for (report, step) in [(first, 2), (queued, 1), (late, 1)] {
            let failed = report.failed.expect("the workflow stopped");
            assert_eq!(failed.step, step, "saved: {saved}");
            assert_eq!(failed.error.code, ErrorCode::UnderHumanControl);
        }
        assert_eq!(shared.person.tab_info(&tab).await.unwrap().url, slow);

        // One sent after the hand-back runs.
        assert!(run("short").await.failed.is_none(), "saved: {saved}");
        assert_eq!(shared.person.tab_info(&tab).await.unwrap().url, next);
    }
}

/// #772: the person's own changes run while they hold the tab and after.
#[tokio::test]
async fn a_person_changes_the_tab_during_and_after_their_own_takeover() {
    let Shared {
        mut person,
        mut agent,
        ..
    } = shared().await;
    let url = "http://fixture.test/slowstart";
    let tab = agent.open_tab(Some(url)).await.unwrap();
    person.browser().take_over(&tab).await.unwrap();
    person.navigate(&tab, url).await.unwrap();
    person.stop(&tab).await.unwrap();
    person.browser().hand_back(&tab).await.unwrap();
    person.stop(&tab).await.unwrap();
    person
        .navigate(&tab, "http://fixture.test/b")
        .await
        .unwrap();
}

/// #501: a load that is under way does not hold up a takeover.
#[tokio::test]
async fn a_takeover_does_not_wait_for_a_load_the_agent_started() {
    let Shared {
        mut person,
        mut agent,
        tab,
        ..
    } = shared().await;
    let loaded = tab.clone();
    let load = tokio::spawn(async move { agent.navigate(&loaded, FAKE_BLOCKING_URL).await });
    tokio::time::sleep(Duration::from_millis(200)).await;
    tokio::time::timeout(Duration::from_secs(2), person.browser().take_over(&tab))
        .await
        .expect("the takeover waited for the load")
        .unwrap();
    assert!(!load.is_finished());
}

/// OCR on #697: a takeover that began and ended while a step ran still
/// stops the workflow, since the person may have changed the page.
#[tokio::test]
async fn a_takeover_that_ended_during_a_step_still_stops_the_workflow() {
    let Shared {
        mut person,
        mut agent,
        tab,
        ..
    } = shared().await;

    let workflow = tokio::spawn({
        let tab = tab.clone();
        async move {
            let steps = steps(json!([
                { "step": "wait", "text": "never shown", "timeout_ms": 10000 },
            ]));
            agent.automation().workflow(&tab, steps).await.unwrap()
        }
    });
    // Take and hand back until the workflow ends, so one cycle surely falls
    // inside its wait whenever it started; it waits 10 s otherwise.
    let cycles = async {
        while !workflow.is_finished() {
            person.browser().take_over(&tab).await.unwrap();
            person.browser().hand_back(&tab).await.unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(5), cycles)
        .await
        .expect("the workflow waited out");

    let report = workflow.await.unwrap();
    let failed = report.failed.expect("the workflow stopped");
    assert_eq!(failed.step, 1);
    assert_eq!(failed.error.code, ErrorCode::UnderHumanControl);
}

/// OCR on #697: a leased tab of a browser that has exited answers
/// tab_closed.
#[tokio::test]
async fn a_lease_ends_with_its_browser() {
    let Shared {
        service,
        mut person,
        mut agent,
        tab,
        ..
    } = shared().await;
    person.browser().take_over(&tab).await.unwrap();
    assert!(service.exit_ignoring_sessions(Duration::ZERO).await);

    let err = agent
        .navigate(&tab, "http://fixture.test/b")
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::TabClosed), "{err}");
    let err = person.browser().hand_back(&tab).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::TabClosed), "{err}");
}

/// Codex on #697: another spelling of the tab id is the same tab.
#[tokio::test]
async fn an_alias_of_the_tab_id_is_blocked_too() {
    let Shared {
        mut person,
        mut agent,
        tab,
        ..
    } = shared().await;
    person.browser().take_over(&tab).await.unwrap();
    let alias = Tab(format!("{}@0", tab.0));
    under_control(agent.navigate(&alias, "http://fixture.test/b").await);
    under_control(agent.close_tab(&alias).await);
}
