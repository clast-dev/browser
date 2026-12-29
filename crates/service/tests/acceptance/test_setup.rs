//! #618: who may set up a tab, what is refused before any of it applies, and
//! that no reply and no journal shows a value or a source.

use clast_browser_sdk::{
    Client, ErrorCode, SetupItem, SetupKind, WorkspaceEngine, WorkspaceOptions,
};
use serde_json::{Value, json};

use super::{Service, journal_day_with_events, journaling_service, ref_of};

const KEY: &str = "fixture-key-4711";
/// Short, as a PIN is. The `x` keeps it out of a random id in the journal.
const PIN: &str = "48x913";

fn item(value: Value) -> SetupItem {
    serde_json::from_value(value).unwrap()
}

async fn agent(service: &Service, options: WorkspaceOptions) -> (Client, Client) {
    let owner = service.owner_token();
    let mut owner = Client::connect(&service.socket, &owner).await.unwrap();
    let grant = owner.create_workspace_on(options).await.unwrap();
    let agent = Client::connect(&service.socket, &grant.token).await;
    (owner, agent.unwrap())
}

#[tokio::test]
async fn only_a_private_test_workspace_takes_setup() {
    let service = Service::start().await;
    let chromium = || WorkspaceOptions::new(WorkspaceEngine::Chromium);
    let (mut owner, mut personal) = agent(&service, chromium()).await;
    // Tab ids count from t1 in each workspace: this one is t2.
    personal.open_tab(None).await.unwrap();
    let tab = personal.open_tab(None).await.unwrap();
    let origin = "http://127.0.0.1:3000";
    let cookie = || item(json!({ "cookie": { "origin": origin, "name": "n", "value": "v" } }));
    let zone = item(json!({ "timezone": "Asia/Tokyo" }));
    let asks = item(json!({ "location_permission": { "origin": origin, "state": "granted" } }));
    let refused = [
        personal.automation().add_test_setup(&tab, zone).await,
        personal.automation().add_test_setup(&tab, asks).await,
        personal.automation().add_test_setup(&tab, cookie()).await,
        personal.automation().remove_test_setup(&tab, None).await,
        personal.automation().list_test_setup(&tab).await,
    ];
    for refused in refused {
        assert_eq!(refused.unwrap_err().code(), Some(ErrorCode::Forbidden));
    }

    let (_, mut private) = agent(&service, chromium().private_test()).await;
    let own = private.open_tab(None).await.unwrap();
    for bad in [
        json!({ "cookie": { "origin": "file:///x", "name": "n", "value": KEY } }),
        json!({ "cookie": { "origin": origin, "name": "n", "value": format!("{KEY};\n") } }),
        json!({ "local_storage": { "origin": "http://a/b", "items": { "k": KEY } } }),
        json!({ "script": { "source": format!("'{KEY}' '{KEY}'") } }),
        json!({ "script": { "source": format!("x = /{KEY}(/") } }),
        json!({ "cookie": { "origin": "http://127.0.0.1:bad", "name": "n", "value": KEY } }),
        json!({ "timezone": "Mars/X" }),
        json!({ "language": "de_DE" }),
        json!({ "location": { "latitude": 0, "longitude": 181 } }),
        json!({ "location_permission": { "origin": "http://*.test", "state": "granted" } }),
    ] {
        let refused = private.automation().add_test_setup(&own, item(bad)).await;
        let refused = refused.unwrap_err();
        assert_eq!(refused.code(), Some(ErrorCode::BadRequest), "{refused}");
        assert!(!refused.to_string().contains(KEY), "{refused}");
    }
    let unknown = private.automation().remove_test_setup(&own, Some("s1"));
    assert_eq!(
        unknown.await.unwrap_err().code(),
        Some(ErrorCode::BadRequest)
    );
    let none = private.automation().list_test_setup(&own).await.unwrap();
    assert!(none.items.is_empty());

    // What was refused leaves the ordinary workspace's journal as it was.
    let many: serde_json::Map<_, _> = (0..300)
        .map(|n| (n.to_string(), json!(format!("Checkout {n}"))))
        .collect();
    let many = item(json!({ "local_storage": { "origin": origin, "items": many } }));
    let refused = personal.automation().add_test_setup(&tab, many).await;
    assert_eq!(refused.unwrap_err().code(), Some(ErrorCode::Forbidden));
    let page = "data:text/html,<title>x</title><button>Checkout 7</button>";
    personal.navigate(&tab, page).await.unwrap();
    let snapshot = personal.snapshot(&tab).await.unwrap().content.text;
    let button = ref_of(&snapshot, "button \"Checkout 7\" [ref=");
    personal.click(&tab, &button).await.unwrap();
    // Two tabs, a navigation and a click; and the refused setup calls.
    let days = owner.automation().journal_list().await.unwrap();
    let mut events = String::new();
    for day in days {
        let shown = owner.automation().journal_show(&day.session, None).await;
        events.push_str(&format!("{:?}", shown.unwrap()));
    }
    assert!(events.contains("Checkout 7"), "{events}");

    // Nor does it reach another workspace's tab.
    let other = private.automation().add_test_setup(&tab, cookie()).await;
    assert_eq!(other.unwrap_err().code(), Some(ErrorCode::UnknownTab));
}

#[tokio::test]
async fn no_reply_or_journal_shows_a_value_or_a_source() {
    let service = journaling_service().await;
    let private = WorkspaceOptions::new(WorkspaceEngine::Chromium).private_test();
    let (mut owner, mut agent) = agent(&service, private).await;
    let tab = agent.open_tab(None).await.unwrap();
    let origin = "http://127.0.0.1:3000";
    let mut shown = Vec::new();
    for add in [
        json!({ "cookie": { "origin": origin, "name": "sid", "value": KEY } }),
        json!({ "local_storage": { "origin": origin, "items": { "token": KEY, "pin": PIN } } }),
        json!({ "script": { "source": format!("throw new Error('{KEY}')") } }),
    ] {
        let add = item(add);
        shown.push(format!("{add:?}"));
        let added = agent.automation().add_test_setup(&tab, add).await;
        shown.push(format!("{:?}", added.unwrap()));
    }
    // The script fails here; its message is for `console` alone. The page
    // shows a value set up, and the journal keeps the name of what is clicked.
    let page = format!(
        "data:text/html,<title>x</title><button>Copy {KEY}</button><button>PIN{PIN}</button>"
    );
    agent.navigate(&tab, &page).await.unwrap();
    let snapshot = agent.snapshot(&tab).await.unwrap().content.text;
    let button = ref_of(&snapshot, "button \"Copy fixture-key-4711\" [ref=");
    agent.click(&tab, &button).await.unwrap();
    let button = ref_of(&snapshot, &format!("button \"PIN{PIN}\" [ref="));
    agent.click(&tab, &button).await.unwrap();
    let listed = agent.automation().list_test_setup(&tab).await.unwrap();
    let [storage, script] = &listed.items[..] else {
        panic!("two items wait: {listed:?}");
    };
    assert_eq!(
        (storage.kind, &*storage.keys),
        (
            SetupKind::LocalStorage,
            &["pin".to_owned(), "token".to_owned()][..]
        )
    );
    assert_eq!(script.error.as_deref(), Some("Error at line 1"));
    shown.push(format!("{listed:?}"));
    agent
        .automation()
        .remove_test_setup(&tab, None)
        .await
        .unwrap();

    // Three items, a navigation, two clicks and a removal, after the tab's
    // opening.
    let day = journal_day_with_events(&mut owner, 8).await;
    let events = owner.automation().journal_show(&day.session, None).await;
    let events = format!("{:?}", events.unwrap());
    for op in ["add_test_setup", "remove_test_setup", "[secret]"] {
        assert!(events.contains(op), "{events}");
    }
    shown.push(events);
    for shown in shown {
        assert!(!shown.contains(KEY) && !shown.contains(PIN), "{shown}");
    }
}

/// With agents' visits recorded, the person's history outlives the test.
#[tokio::test]
async fn the_history_keeps_no_value_a_page_shows() {
    let service = Service::launch(|cmd| {
        let state = cmd
            .get_args()
            .skip_while(|arg| *arg != "--state-dir")
            .nth(1);
        let state = std::path::PathBuf::from(state.unwrap());
        std::fs::create_dir_all(&state).unwrap();
        let settings = "[history]\nrecord_agents = \"on\"\n";
        std::fs::write(state.join("settings.toml"), settings).unwrap();
    })
    .await;
    let private = WorkspaceOptions::new(WorkspaceEngine::Chromium).private_test();
    let (mut owner, mut agent) = agent(&service, private).await;
    let base = super::fixtures().await;
    let tab = agent.open_tab(None).await.unwrap();
    let items = json!({ "origin": base, "items": { "token": KEY } });
    let storage = item(json!({ "local_storage": items }));
    agent
        .automation()
        .add_test_setup(&tab, storage)
        .await
        .unwrap();
    let shows = item(json!({ "script": { "source":
        "addEventListener('load', () => document.title = 'Token ' + localStorage.token)" } }));
    agent
        .automation()
        .add_test_setup(&tab, shows)
        .await
        .unwrap();
    agent
        .navigate(&tab, &format!("{base}/counter.html?t={KEY}"))
        .await
        .unwrap();
    let title = agent.tab_info(&tab).await.unwrap().title.text;
    assert_eq!(title, format!("Token {KEY}"), "the page itself shows it");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let visits = owner.browser().history(None, None).await.unwrap();
        assert!(!format!("{visits:?}").contains(KEY), "{visits:?}");
        if visits.iter().any(|v| v.title.starts_with("Token ")) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "no such visit: {visits:?}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
}
