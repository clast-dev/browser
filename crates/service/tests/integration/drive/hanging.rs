//! #825: a person's input waits in a tab whose page hangs, and they go on in
//! another tab.

use std::pin::pin;

use clast_browser_sdk::{JoinRole, MultiplexClient, Op, Reply};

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
    connect_as(env, &env.owner).await
}

async fn app_token(env: &Env) -> String {
    let mut owner = env.owner().await;
    let issued = owner
        .browser()
        .issue_grant(&env.session, "Viewer", JoinRole::App)
        .await;
    issued.unwrap().token
}

async fn connect_as(env: &Env, token: &str) -> MultiplexClient {
    Client::connect_negotiated(&env.socket, token)
        .await
        .unwrap()
        .multiplex()
        .expect("the service supports v4")
        .clone()
}

fn drive_op(env: &Env, tab: &Tab, input: DriveInput) -> Op {
    Op::Drive {
        session: env.session.clone(),
        tab: tab.0.clone(),
        input,
        popups: false,
        press: Default::default(),
    }
}

async fn drive(client: &MultiplexClient, env: &Env, tab: &Tab, input: DriveInput) {
    let op = drive_op(env, tab, input);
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

/// Sends the call and checks that it gets no answer.
async fn still_waits<T>(call: impl Future<Output = T>) {
    let answered = tokio::time::timeout(Duration::from_millis(100), call).await;
    assert!(answered.is_err(), "the page hangs");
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

/// The person gives up on the press that hangs, and their window closes while
/// the button in its page is still coming up.
#[tokio::test]
async fn a_hang_up_during_the_cleanup_of_an_earlier_tab_is_reported() {
    let (env, other) = start_hanging().await;
    let mut events = env.events().await;
    {
        let client = connect(&env).await;
        {
            let mut hanging = pin!(drive(&client, &env, &env.tab, down(1.0, 2.0)));
            tokio::select! {
                () = &mut hanging => panic!("the page hangs"),
                event = lease_event(&mut events) => assert_eq!(event, taken(&env.tab)),
            }
            take_at_once(&client, &env, &other).await;
            assert_eq!(lease_event(&mut events).await, taken(&other));
        }
        // The cleanup is on its way, and waits for the page.
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let back = |tab: &Tab| Event::HandedBack {
        tab: tab.0.clone(),
        disconnected: true,
    };
    assert_eq!(lease_event(&mut events).await, back(&other));
    awake(&env);
    assert_eq!(lease_event(&mut events).await, back(&env.tab));
}

/// A click back in the first tab waits for its cleanup, and does not land once
/// the person went on to a third tab.
#[tokio::test]
async fn a_click_that_waits_for_a_cleanup_takes_no_tab_from_a_newer_one() {
    let (env, other) = start_hanging().await;
    let newest = second_tab(&env).await;
    let (first, second, third) = tokio::join!(connect(&env), connect(&env), connect(&env));
    let mut hanging = pin!(drive(&first, &env, &env.tab, click(1.0, 2.0)));
    still_waits(&mut hanging).await;
    take_at_once(&second, &env, &other).await;
    let mut waiting = pin!(third.request(drive_op(&env, &env.tab, click(5.0, 6.0))));
    still_waits(&mut waiting).await;
    take_at_once(&second, &env, &newest).await;

    awake(&env);
    hanging.await;
    let ended = waiting.await.unwrap().result.unwrap_err();
    assert_eq!(ended.code(), Some(ErrorCode::Interrupted));
    assert!(drives(&env, &second, &newest).await);
    assert_eq!(env.lines("drive_click t1"), ["drive_click t1 1,2 1"]);
}

/// The same from one connection, whose calls to a tab wait for each other: the
/// click that came before the other tab was taken ends, a later one lands.
#[tokio::test]
async fn a_click_behind_a_hanging_one_takes_no_tab_from_a_newer_one() {
    for click_back in [false, true] {
        let (env, other) = start_hanging().await;
        let client = connect(&env).await;
        let mut events = env.events().await;
        let click_at = |x| client.request(drive_op(&env, &env.tab, click(x, 2.0)));
        let mut hanging = pin!(click_at(1.0));
        tokio::select! {
            _ = &mut hanging => panic!("the page hangs"),
            event = lease_event(&mut events) => assert_eq!(event, taken(&env.tab)),
        }
        let mut older = pin!(click_at(2.0));
        still_waits(&mut older).await;
        take_at_once(&client, &env, &other).await;
        let mut newest = pin!(click_at(3.0));
        if click_back {
            still_waits(&mut newest).await;
        }

        awake(&env);
        hanging.await.unwrap().result.unwrap();
        let ended = older.await.unwrap().result.unwrap_err();
        assert_eq!(ended.code(), Some(ErrorCode::Interrupted));
        let mut landed = vec!["drive_click t1 1,2 1"];
        if click_back {
            newest.await.unwrap().result.unwrap();
            landed.push("drive_click t1 3,2 1");
        }
        let driven = if click_back { &env.tab } else { &other };
        assert!(drives(&env, &client, driven).await);
        assert_eq!(env.lines("drive_click t1"), landed);
    }
}

/// The person clicks back in the first tab, then again in the one they still
/// drive: that is their newest click.
#[tokio::test]
async fn a_click_in_the_driven_tab_ends_one_that_waits_in_another() {
    let (env, other) = start_hanging().await;
    let client = connect(&env).await;
    let mut events = env.events().await;
    let mut hanging = pin!(drive(&client, &env, &env.tab, click(1.0, 2.0)));
    tokio::select! {
        () = &mut hanging => panic!("the page hangs"),
        event = lease_event(&mut events) => assert_eq!(event, taken(&env.tab)),
    }
    take_at_once(&client, &env, &other).await;
    let mut back = pin!(client.request(drive_op(&env, &env.tab, click(5.0, 6.0))));
    still_waits(&mut back).await;
    take_at_once(&client, &env, &other).await;

    awake(&env);
    hanging.await;
    let ended = back.await.unwrap().result.unwrap_err();
    assert_eq!(ended.code(), Some(ErrorCode::Interrupted));
    assert!(drives(&env, &client, &other).await);
    assert_eq!(env.lines("drive_click t1"), ["drive_click t1 1,2 1"]);
}

/// The person hands the other tab back while clicks still wait in the first
/// one: a click from before they went on stays old, one they made after their
/// last input there lands.
#[tokio::test]
async fn a_hand_back_makes_no_waiting_click_new_again() {
    for click_back in [false, true] {
        let (env, other) = start_hanging().await;
        let client = connect(&env).await;
        let mut events = env.events().await;
        let click_at = |x| client.request(drive_op(&env, &env.tab, click(x, 2.0)));
        let mut hanging = pin!(click_at(1.0));
        tokio::select! {
            _ = &mut hanging => panic!("the page hangs"),
            event = lease_event(&mut events) => assert_eq!(event, taken(&env.tab)),
        }
        let mut older = pin!(click_at(2.0));
        still_waits(&mut older).await;
        take_at_once(&client, &env, &other).await;
        assert_eq!(lease_event(&mut events).await, taken(&other));
        let mut newest = pin!(click_at(3.0));
        if click_back {
            still_waits(&mut newest).await;
        }
        let end = Op::DriveEnd {
            session: env.session.clone(),
            tab: other.0.clone(),
        };
        client.request(end).await.unwrap().result.unwrap();
        assert_eq!(lease_event(&mut events).await, handed_back(&other));

        awake(&env);
        hanging.await.unwrap().result.unwrap();
        assert_eq!(lease_event(&mut events).await, handed_back(&env.tab));
        let ended = older.await.unwrap().result.unwrap_err();
        assert_eq!(ended.code(), Some(ErrorCode::Interrupted));
        let mut landed = vec!["drive_click t1 1,2 1"];
        if click_back {
            newest.await.unwrap().result.unwrap();
            landed.push("drive_click t1 3,2 1");
            assert!(drives(&env, &client, &env.tab).await);
            agent_is_refused(&env, &env.tab).await;
        } else {
            let mut agent = env.agent().await;
            agent.navigate(&env.tab, HANGS).await.unwrap();
        }
        assert_eq!(env.lines("drive_click t1"), landed);
    }
}

/// Nor does closing the window that took the other tab.
#[tokio::test]
async fn a_closed_window_makes_no_waiting_click_new_again() {
    let (env, other) = start_hanging().await;
    let (first, second) = (connect(&env).await, connect(&env).await);
    let mut events = env.events().await;
    let click_at = |x| first.request(drive_op(&env, &env.tab, click(x, 2.0)));
    let mut hanging = pin!(click_at(1.0));
    still_waits(&mut hanging).await;
    let mut older = pin!(click_at(2.0));
    still_waits(&mut older).await;
    assert_eq!(lease_event(&mut events).await, taken(&env.tab));
    // The answer to a later call, in no queue, says that the service has the click.
    assert!(!drives(&env, &first, &other).await);
    take_at_once(&second, &env, &other).await;
    assert_eq!(lease_event(&mut events).await, taken(&other));
    drop(second);
    let back = lease_event(&mut events).await;
    assert!(matches!(back, Event::HandedBack { tab, .. } if tab == other.0));

    awake(&env);
    hanging.await.unwrap().result.unwrap();
    let ended = older.await.unwrap().result.unwrap_err();
    assert_eq!(ended.code(), Some(ErrorCode::Interrupted));
    assert_eq!(env.lines("drive_click t1"), ["drive_click t1 1,2 1"]);
}

/// The late cleanup of the first tab lets go of no button in the next one.
#[tokio::test]
async fn a_button_down_in_the_next_tab_stays_down_through_a_late_hand_back() {
    let (env, other) = start_hanging().await;
    let client = connect(&env).await;
    let mut events = env.events().await;
    let mut hanging = pin!(drive(&client, &env, &env.tab, down(1.0, 2.0)));
    tokio::select! {
        () = &mut hanging => panic!("the page hangs"),
        event = lease_event(&mut events) => assert_eq!(event, taken(&env.tab)),
    }
    drive(&client, &env, &other, down(3.0, 4.0)).await;
    assert_eq!(lease_event(&mut events).await, taken(&other));
    awake(&env);
    hanging.await;
    assert_eq!(lease_event(&mut events).await, handed_back(&env.tab));
    assert_eq!(env.lines("drive_up"), ["drive_up t1 -1,-1 0"]);

    let up = DriveInput::Up {
        x: 5.0,
        y: 6.0,
        count: 1,
    };
    drive(&client, &env, &other, up).await;
    let released = [
        "drive_up t1 -1,-1 0".into(),
        format!("drive_up {} 5,6 1", other.0),
    ];
    assert_eq!(env.lines("drive_up"), released);
}

/// An app's hang-up hands back all its tabs at once: one whose page still
/// hangs waits for its own cleanup.
#[tokio::test]
async fn hanging_up_leaves_a_button_down_in_no_tab_an_agent_gets() {
    let (env, other) = start_hanging().await;
    let token = app_token(&env).await;
    let mut events = env.events().await;
    {
        let client = connect_as(&env, &token).await;
        let mut hanging = pin!(drive(&client, &env, &env.tab, down(1.0, 2.0)));
        tokio::select! {
            () = &mut hanging => panic!("the page hangs"),
            event = lease_event(&mut events) => assert_eq!(event, taken(&env.tab)),
        }
        take_at_once(&client, &env, &other).await;
        assert_eq!(lease_event(&mut events).await, taken(&other));
    }
    let back = lease_event(&mut events).await;
    assert!(matches!(&back, Event::HandedBack { tab, .. } if *tab == other.0));
    let early = tokio::time::timeout(Duration::from_millis(200), lease_event(&mut events)).await;
    assert!(
        early.is_err(),
        "handed back while the page hangs: {early:?}"
    );

    awake(&env);
    let back = Event::HandedBack {
        tab: env.tab.0.clone(),
        disconnected: true,
    };
    assert_eq!(lease_event(&mut events).await, back);
    assert_eq!(env.lines("drive_up"), ["drive_up t1 -1,-1 0"]);
}

#[tokio::test]
async fn an_app_is_refused_while_another_waits_for_the_agent_to_take_its_tab() {
    let env = start().await;
    let other = second_tab(&env).await;
    let token = app_token(&env).await;
    let (mut presser, mut agent) = (env.agent().await, env.agent().await);
    let stall = "http://fixture.test/stall";
    agent.navigate(&env.tab, stall).await.unwrap();
    let (first, second) = (
        connect_as(&env, &token).await,
        connect_as(&env, &token).await,
    );
    let mut pressing = pin!(presser.key_down(&env.tab, "a"));
    let mut taking = pin!(drive(&first, &env, &env.tab, click(1.0, 2.0)));
    still_waits(&mut pressing).await;
    still_waits(&mut taking).await;

    let refused = second.request(drive_op(&env, &other, click(3.0, 4.0)));
    let refused = refused.await.unwrap().result.unwrap_err();
    assert_eq!(refused.code(), Some(ErrorCode::Busy));

    agent
        .navigate(&env.tab, "http://fixture.test/a")
        .await
        .unwrap();
    let (pressed, ()) = tokio::join!(pressing, taking);
    pressed.unwrap();
    assert_eq!(env.lines("drive_"), ["drive_click t1 1,2 1"]);
}

/// The take of the first tab still waits for the agent's call in its page:
/// the person went on, so it ends without a click that lands much later.
#[tokio::test]
async fn an_agents_call_that_hangs_keeps_no_other_tab_from_the_person() {
    let env = start().await;
    let other = second_tab(&env).await;
    let mut events = env.events().await;
    let (mut presser, mut agent) = (env.agent().await, env.agent().await);
    let stall = "http://fixture.test/stall";
    agent.navigate(&env.tab, stall).await.unwrap();
    let person = connect(&env).await;
    let mut pressing = pin!(presser.key_down(&env.tab, "a"));
    let mut taking = pin!(person.request(drive_op(&env, &env.tab, click(1.0, 2.0))));
    still_waits(&mut pressing).await;
    still_waits(&mut taking).await;
    take_at_once(&person, &env, &other).await;
    assert_eq!(lease_event(&mut events).await, taken(&other));
    let ended = taking.await.unwrap().result.unwrap_err();
    assert_eq!(ended.code(), Some(ErrorCode::Interrupted));

    let next = "http://fixture.test/a";
    agent.navigate(&env.tab, next).await.unwrap();
    pressing.await.unwrap();
    assert!(drives(&env, &person, &other).await);
    let clicked = format!("drive_click {} 3,4 1", other.0);
    assert_eq!(env.lines("drive_"), [clicked]);
}
