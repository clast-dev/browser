use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::task::Poll;

use clast_browser_engine::Engine;
use clast_browser_engine_fake::DrivingEngine;
use clast_browser_sdk::{
    Area, Client, Error, ErrorCode, Event, MultiplexClient, MultiplexReply, Op, Reply,
    Subscription, Watch,
};

use super::{Env, FAKE_BLOCKING_URL, FAKE_PNG, WAIT, navigate, start, timeout};

async fn connect(env: &Env, token: &str) -> MultiplexClient {
    Client::connect_negotiated(&env.socket, token)
        .await
        .unwrap()
        .multiplex()
        .expect("the service supports v4")
        .clone()
}

async fn within<T>(work: impl Future<Output = T>) -> T {
    timeout(WAIT, work).await.expect("SDK operation timed out")
}

// Poll once to enqueue the call without giving it a chance to finish.
async fn start_call<F: Future>(future: F) -> Pin<Box<F>> {
    let mut future = Box::pin(future);
    poll_fn(|cx| {
        assert!(future.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    future
}

async fn next_event(events: &mut Subscription, predicate: impl Fn(&Event) -> bool) -> Event {
    loop {
        let event = events.next().await.unwrap().expect("subscription ended");
        if predicate(&event) {
            return event;
        }
    }
}

async fn watch_url(watch: &mut Watch, url: &str) {
    loop {
        let frame = watch.next().await.unwrap().expect("watch ended");
        assert_eq!(frame.image, FAKE_PNG);
        if frame.url.as_deref() == Some(url) {
            return;
        }
    }
}

async fn request(client: &MultiplexClient, op: Op) -> Reply {
    match client.request(op).await.unwrap().result.unwrap() {
        MultiplexReply::Reply(reply) => reply,
        other => panic!("expected a non-image reply, got {other:?}"),
    }
}

#[tokio::test]
async fn both_sdk_clients_query_workspace_capabilities() {
    within(async {
        let env = start().await;
        let expected = DrivingEngine(env.log.clone()).capabilities();
        let mut v3 = env.agent().await;
        let v4 = connect(&env, &env.token).await;
        assert_eq!(
            v3.workspace_capabilities().await.unwrap().capabilities,
            expected
        );
        assert_eq!(
            v4.workspace_capabilities().await.unwrap().capabilities,
            expected
        );

        let mut owner_v3 = env.owner().await;
        let owner_v4 = connect(&env, &env.owner).await;
        assert_eq!(
            owner_v3
                .session_capabilities(&env.session)
                .await
                .unwrap()
                .capabilities,
            expected
        );
        assert_eq!(
            owner_v4
                .session_capabilities(&env.session)
                .await
                .unwrap()
                .capabilities,
            expected
        );
        assert_eq!(
            v4.session_capabilities(&env.session)
                .await
                .unwrap_err()
                .code(),
            Some(ErrorCode::Forbidden)
        );
        assert_eq!(
            owner_v3
                .session_capabilities("missing")
                .await
                .unwrap_err()
                .code(),
            Some(ErrorCode::UnknownSession)
        );
    })
    .await;
}

#[tokio::test]
async fn set_viewport_is_unsupported_without_an_engine_capability() {
    within(async {
        let env = start().await;
        let v4 = connect(&env, &env.token).await;
        let error = v4.set_viewport(&env.tab, None).await.unwrap_err();
        assert_eq!(error.code(), Some(ErrorCode::Unsupported));
    })
    .await;
}

#[tokio::test]
async fn emulate_media_is_unsupported_without_an_engine_capability() {
    use clast_browser_sdk::{ColorScheme, MediaFeatures, ReducedMotion};

    within(async {
        let env = start().await;
        let client = connect(&env, &env.token).await;
        let error = client
            .emulate_media(
                &env.tab,
                MediaFeatures {
                    color_scheme: Some(ColorScheme::Dark),
                    reduced_motion: Some(ReducedMotion::Reduce),
                },
            )
            .await
            .unwrap_err();
        assert_eq!(error.code(), Some(ErrorCode::Unsupported));
    })
    .await;
}

#[tokio::test]
async fn emulate_device_is_unsupported_without_an_engine_capability() {
    use clast_browser_sdk::DeviceEmulation;

    within(async {
        let env = start().await;
        let client = connect(&env, &env.token).await;
        let phone = client.emulate_device(&env.tab, Some("phone"), DeviceEmulation::default());
        assert_eq!(
            phone.await.unwrap_err().code(),
            Some(ErrorCode::Unsupported)
        );
    })
    .await;
}

#[tokio::test]
async fn sdk_workspace_overlaps_calls_events_and_binary_screenshots() {
    within(async {
        let env = start().await;
        let mut sequential = Client::connect_negotiated(&env.socket, &env.token).await.unwrap();
        let client = sequential.multiplex().unwrap().clone();
        let other = sequential.open_tab(None).await.unwrap();
        let mut events = client.subscribe().await.unwrap();
        let blocked = start_call(client.request(navigate(&env.tab.0, FAKE_BLOCKING_URL))).await;
        let url = "http://fixture.test/sdk-overlap";
        let in_flight = start_call(client.request(navigate(&other.0, url))).await;
        let shot = client.screenshot_of(&other, Area::Viewport);
        let event = next_event(&mut events, |event| {
            matches!(event, Event::NavigationCommitted { tab, url: seen } if tab == &other.0 && seen == url)
        });
        let (reply, shot, _) = tokio::join!(in_flight, shot, event);
        assert!(matches!(reply.unwrap().result.unwrap(), MultiplexReply::Reply(Reply::Done)));
        assert_eq!(shot.unwrap().png, FAKE_PNG);
        assert_eq!(sequential.screenshot(&other).await.unwrap().png, FAKE_PNG);
        drop(blocked);
        assert!(matches!(request(&client, navigate(&env.tab.0, url)).await, Reply::Done));
    }).await;
}

#[tokio::test]
async fn sdk_closes_owner_streams_independently_and_keeps_workspace_claims() {
    within(async {
        let env = start().await;
        let owner = connect(&env, &env.owner).await;
        let agent = connect(&env, &env.token).await;
        let Err(forbidden) = agent.watch(&env.session, &env.tab).await else {
            panic!("workspace token opened an owner stream");
        };
        assert_eq!(forbidden.code(), Some(ErrorCode::Forbidden));
        let mut first = owner.watch(&env.session, &env.tab).await.unwrap();
        let mut second = owner.watch(&env.session, &env.tab).await.unwrap();
        let profile = owner.attach_profile().await.unwrap();
        assert!(!profile.store().is_empty());
        assert_eq!(first.next().await.unwrap().unwrap().image, FAKE_PNG);
        let mut claims = agent.note_claims("reader").await.unwrap();
        claims.claim(&env.tab).await.unwrap();
        let mut rival = connect(&env, &env.token)
            .await
            .note_claims("rival")
            .await
            .unwrap();

        assert!(matches!(
            request(&owner, Op::ListSessions).await,
            Reply::Sessions { .. }
        ));
        first.close().await.unwrap();
        profile.close().await.unwrap();
        let profile = owner.attach_profile().await.unwrap();
        let subscriber = agent.subscribe().await.unwrap();
        subscriber.close().await.unwrap();
        assert_eq!(
            rival.claim(&env.tab).await.unwrap_err().code(),
            Some(ErrorCode::Claimed)
        );

        let url = "http://fixture.test/after-sdk-close";
        assert!(matches!(
            request(&agent, navigate(&env.tab.0, url)).await,
            Reply::Done
        ));
        watch_url(&mut second, url).await;
        claims.close().await.unwrap();
        rival.claim(&env.tab).await.unwrap();
        drop(profile);
    })
    .await;
}

#[tokio::test]
async fn sdk_cancel_preserves_tab_order_and_service_hangup_reaches_pending_work() {
    within(async {
        let env = start().await;
        let client = connect(&env, &env.token).await;
        let mut events = client.subscribe().await.unwrap();
        let tab = &env.tab.0;
        let first = "http://fixture.test/first";
        let last = "http://fixture.test/last";
        let blocked = start_call(client.request(navigate(tab, FAKE_BLOCKING_URL))).await;
        let moved_first = start_call(client.request(navigate(tab, first))).await;
        let skipped =
            start_call(client.request(navigate(tab, "http://fixture.test/skipped"))).await;
        let moved_last = start_call(client.request(navigate(tab, last))).await;
        assert!(matches!(
            request(&client, Op::ListTabs).await,
            Reply::Tabs { .. }
        ));
        drop(skipped);
        drop(blocked);
        let (a, b) = tokio::join!(moved_first, moved_last);
        for reply in [a, b] {
            assert!(matches!(
                reply.unwrap().result.unwrap(),
                MultiplexReply::Reply(Reply::Done)
            ));
        }
        for expected in [first, last] {
            let event = next_event(&mut events, |event| {
                matches!(event, Event::NavigationCommitted { tab: changed, .. } if changed == tab)
            }).await;
            assert_eq!(
                event,
                Event::NavigationCommitted {
                    tab: tab.clone(),
                    url: expected.into()
                }
            );
        }
        assert!(
            matches!(request(&client, Op::TabInfo { tab: tab.clone() }).await,
            Reply::TabInfo { url, .. } if url == last)
        );

        let pending = start_call(client.request(navigate(tab, FAKE_BLOCKING_URL))).await;
        let queued = start_call(client.request(navigate(tab, first))).await;
        assert!(matches!(
            request(&client, Op::ListTabs).await,
            Reply::Tabs { .. }
        ));
        env._service.set_end_grace(std::time::Duration::ZERO);
        env.owner()
            .await
            .browser()
            .end_session(&env.session)
            .await
            .unwrap();
        for reply in [pending.await, queued.await] {
            assert_connection_lost(reply.unwrap_err());
        }
        assert_connection_lost(events.next().await.unwrap_err());
    })
    .await;
}

fn assert_connection_lost(error: Error) {
    assert!(
        matches!(error, Error::Io(ref io) if io.kind() == std::io::ErrorKind::ConnectionAborted),
        "{error}"
    );
}

#[tokio::test]
async fn sdk_unpolled_subscription_reports_lag_without_stalling_calls() {
    within(async {
        let env = start().await;
        let sequential = Client::connect_negotiated(&env.socket, &env.token)
            .await
            .unwrap();
        let client = sequential.multiplex().unwrap().clone();
        let mut events = sequential.subscribe().await.unwrap();
        for index in 0..96 {
            let url = format!("http://fixture.test/burst/{index}");
            assert!(matches!(
                request(&client, navigate(&env.tab.0, &url)).await,
                Reply::Done
            ));
        }
        let event = next_event(&mut events, |event| matches!(event, Event::Lagged { .. })).await;
        assert!(matches!(event, Event::Lagged { missed: Some(n) } if n > 0));
        let url = "http://fixture.test/after-lag";
        assert!(matches!(
            request(&client, navigate(&env.tab.0, url)).await,
            Reply::Done
        ));
        next_event(
            &mut events,
            |event| matches!(event, Event::NavigationCommitted { url: seen, .. } if seen == url),
        )
        .await;
    })
    .await;
}
