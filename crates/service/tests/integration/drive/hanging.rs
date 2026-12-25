//! #825: a person's input waits in a tab whose page hangs, and they go on in
//! another tab.

use std::pin::pin;

use clast_browser_sdk::{MultiplexClient, Op, Reply};

use super::*;

const HANGS: &str = "http://fixture.test/hangs";

/// An environment whose first tab hangs, and a second tab that does not.
async fn start_hanging() -> (Env, Tab) {
    let env = start().await;
    env.agent().await.navigate(&env.tab, HANGS).await.unwrap();
    let other = second_tab(&env).await;
    (env, other)
}

async fn connect(env: &Env) -> MultiplexClient {
    Client::connect_negotiated(&env.socket, &env.owner)
        .await
        .unwrap()
        .multiplex()
        .expect("the service supports v4")
        .clone()
}

async fn drive(client: &MultiplexClient, env: &Env, tab: &Tab, input: DriveInput) {
    let op = Op::Drive {
        session: env.session.clone(),
        tab: tab.0.clone(),
        input,
        popups: false,
    };
    client.request(op).await.unwrap().result.unwrap();
}

async fn take_at_once(client: &MultiplexClient, env: &Env, tab: &Tab) {
    let input = drive(client, env, tab, click(3.0, 4.0));
    let taken = tokio::time::timeout(Duration::from_secs(1), input).await;
    taken.expect("the tab is taken within a second");
}

fn awake(env: &Env) {
    env.log.lock().unwrap().push("awake".into());
}

fn taken(tab: &Tab) -> Event {
    Event::TakenOver { tab: tab.0.clone() }
}

fn handed_back(tab: &Tab) -> Event {
    Event::HandedBack {
        tab: tab.0.clone(),
        disconnected: false,
    }
}

async fn drives(env: &Env, client: &MultiplexClient, tab: &Tab) -> bool {
    let op = Op::WatchedDialog {
        session: env.session.clone(),
        tab: tab.0.clone(),
        answer: None,
    };
    let reply = client.request(op).await.unwrap().result.unwrap();
    match reply {
        clast_browser_sdk::MultiplexReply::Reply(Reply::WatchedDialog { driving, .. }) => driving,
        other => panic!("a watched dialog answered {other:?}"),
    }
}

async fn agent_is_refused(env: &Env, tab: &Tab) {
    let moved = env.agent().await.navigate(tab, HANGS).await;
    assert_eq!(code(moved), Some(ErrorCode::UnderHumanControl));
}

/// The person presses in the hanging tab on `first`, then takes the other
/// tab on `second`.
async fn takes_the_other_tab(
    env: &Env,
    other: &Tab,
    first: &MultiplexClient,
    second: &MultiplexClient,
) {
    let mut events = env.events().await;
    let mut hanging = pin!(drive(first, env, &env.tab, down(1.0, 2.0)));
    let event = tokio::select! {
        () = &mut hanging => panic!("the page hangs"),
        event = lease_event(&mut events) => event,
    };
    assert_eq!(event, taken(&env.tab));

    tokio::select! {
        () = &mut hanging => panic!("the page hangs"),
        () = take_at_once(second, env, other) => {}
    }
    assert_eq!(lease_event(&mut events).await, taken(other));
    agent_is_refused(env, other).await;
    // The first input is not over: the agent does not get its tab yet.
    agent_is_refused(env, &env.tab).await;
    assert!(!drives(env, first, &env.tab).await);
    assert!(drives(env, second, other).await);

    awake(env);
    hanging.await;
    assert_eq!(lease_event(&mut events).await, handed_back(&env.tab));
    // Its press landed, and was undone before the agent got the tab.
    assert_eq!(
        env.lines("drive_"),
        [
            format!("drive_click {} 3,4 1", other.0),
            "drive_down t1 1,2 1".into(),
            "drive_move t1 -1,-1 true".into(),
            "drive_up t1 -1,-1 0".into(),
        ]
    );
    let mut agent = env.agent().await;
    agent
        .navigate(&env.tab, "http://fixture.test/b")
        .await
        .unwrap();
    agent_is_refused(env, other).await;
    assert!(drives(env, second, other).await);
}

#[tokio::test]
async fn a_hanging_page_keeps_no_other_tab_from_the_same_connection() {
    let (env, other) = start_hanging().await;
    let client = connect(&env).await;
    takes_the_other_tab(&env, &other, &client, &client).await;
}

#[tokio::test]
async fn a_hanging_page_keeps_no_other_tab_from_another_connection() {
    let (env, other) = start_hanging().await;
    let (first, second) = (connect(&env).await, connect(&env).await);
    takes_the_other_tab(&env, &other, &first, &second).await;
}

#[tokio::test]
async fn a_tab_taken_again_after_its_page_hung_stays_with_the_person() {
    let (env, other) = start_hanging().await;
    let client = connect(&env).await;
    let mut events = env.events().await;
    let mut hanging = pin!(drive(&client, &env, &env.tab, click(1.0, 2.0)));
    tokio::select! {
        () = &mut hanging => panic!("the page hangs"),
        event = lease_event(&mut events) => assert_eq!(event, taken(&env.tab)),
    }
    take_at_once(&client, &env, &other).await;
    assert_eq!(lease_event(&mut events).await, taken(&other));

    let again = async {
        // Sent while the first click still waits.
        let again = drive(&client, &env, &env.tab, click(5.0, 6.0));
        let wake = async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            awake(&env);
        };
        tokio::join!(again, wake);
    };
    tokio::join!(hanging, again);
    for event in [handed_back(&env.tab), handed_back(&other), taken(&env.tab)] {
        assert_eq!(lease_event(&mut events).await, event);
    }
    assert!(drives(&env, &client, &env.tab).await);
    agent_is_refused(&env, &env.tab).await;
    let mut agent = env.agent().await;
    agent
        .navigate(&other, "http://fixture.test/b")
        .await
        .unwrap();
}

#[tokio::test]
async fn hanging_up_hands_back_the_hanging_tab_and_the_one_after_it() {
    let (env, other) = start_hanging().await;
    let mut events = env.events().await;
    {
        let client = connect(&env).await;
        let mut hanging = pin!(drive(&client, &env, &env.tab, click(1.0, 2.0)));
        tokio::select! {
            () = &mut hanging => panic!("the page hangs"),
            event = lease_event(&mut events) => assert_eq!(event, taken(&env.tab)),
        }
        take_at_once(&client, &env, &other).await;
        assert_eq!(lease_event(&mut events).await, taken(&other));
    }
    let mut back = Vec::new();
    for _ in 0..2 {
        match lease_event(&mut events).await {
            Event::HandedBack { tab, .. } => back.push(tab),
            other => panic!("expected a hand back, got {other:?}"),
        }
    }
    back.sort();
    assert_eq!(back, [env.tab.0.clone(), other.0.clone()]);
}
