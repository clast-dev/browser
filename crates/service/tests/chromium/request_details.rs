//! #200: what one request sent and got back, read by the public SDK from
//! real Chromium, with no credential, workflow secret or password field
//! value in any reply about the tab's traffic.

use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use clast_browser_sdk::{
    Client, ErrorCode, NetworkFilter, SecretValue, Step, Tab, Target, Text, WorkspaceEngine,
    WorkspaceOptions, describe_request,
};

#[path = "../../../../tests/support/request_details.rs"]
mod fixture;
use fixture::{api, assert_json, body, details, until_title, value};

/// Typed into a password field named `field7`. A URL, a form and JSON each
/// escape its characters differently.
const PASSWORD: &str = "pä\"ss/ w&rd+1";
const SECRET: &str = "wörk/flow \"secret\"";

struct Service {
    child: Child,
    _state: tempfile::TempDir,
    client: Client,
}

impl Service {
    async fn start() -> Self {
        let state = tempfile::tempdir().unwrap();
        let socket = state.path().join("browser.sock");
        let dir = state.path().join("state");
        let child = Command::new(env!("CARGO_BIN_EXE_clast-browserd"))
            .arg("--socket")
            .arg(&socket)
            .arg("--state-dir")
            .arg(&dir)
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        // The first run downloads the pinned Chromium.
        let deadline = Instant::now() + Duration::from_secs(600);
        while clast_browser_os::local::Stream::connect(&socket)
            .await
            .is_err()
        {
            assert!(Instant::now() < deadline, "clast-browserd did not start");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let owner = std::fs::read_to_string(dir.join("owner-token")).unwrap();
        let mut owner = Client::connect(&socket, &owner).await.unwrap();
        let grant = owner
            .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium))
            .await
            .unwrap();
        let client = Client::connect(&socket, &grant.token).await.unwrap();
        Self {
            child,
            _state: state,
            client,
        }
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        crate::processes::stop(&mut self.child);
    }
}

fn assert_hidden(all: &str, value: &str) {
    if let Some((before, after)) = all.split_once(value) {
        let skip = before.chars().count().saturating_sub(200);
        let before: String = before.chars().skip(skip).collect();
        let after: String = after.chars().take(200).collect();
        panic!("{value} shows in: {before}>>>{value}<<<{after}");
    }
}

/// Every reply about the tab's traffic, as text.
async fn everything(c: &mut Client, tab: &Tab) -> String {
    let log = c
        .inspect()
        .network(tab, NetworkFilter::default())
        .await
        .unwrap();
    let mut all = serde_json::to_string(&log).unwrap();
    for r in &log.requests {
        let d = c.inspect().request_details(tab, &r.id, None).await.unwrap();
        all += &serde_json::to_string(&d).unwrap();
        all += &describe_request(&d);
        // A redirect or a document that is gone has no body left.
        if let Ok(body) = c.inspect().response_body(tab, &r.id, None).await {
            assert_eq!(body.base64, None, "{r:?}");
            all += &body.text.unwrap().text;
        }
    }
    all
}

#[tokio::test]
async fn a_request_shows_what_it_sent_and_no_credential() {
    let (mut service, base) = (Service::start().await, api().await);
    let c = &mut service.client;
    let tab = c.open_tab(Some(&base)).await.unwrap();
    until_title(c, &tab, "Sent").await;

    let json = details(c, &tab, "/api/json").await;
    assert_json(&json);
    let step = &json.steps[0];
    assert_eq!(value(&step.request_headers, "Cookie"), Some("[redacted]"));
    let script = json.script.as_ref().unwrap();
    assert_eq!(script.url, format!("{base}/"));
    assert!(script.line > 1 && json.timing.response_ms > Some(0.0));
    assert_eq!(json.origin, base);

    let graphql = body(&details(c, &tab, "/api/graphql").await.steps[0]);
    assert_eq!(graphql["operationName"], "FindShoes");
    assert_eq!(graphql["variables"]["size"], 42);

    let redirected = details(c, &tab, "/api/old").await;
    let steps: Vec<_> = redirected
        .steps
        .iter()
        .map(|s| (s.url.trim_start_matches(&base), s.status))
        .collect();
    let target = "/api/new?token=[redacted]&page=3";
    assert_eq!(steps, [("/api/old", Some(302)), (target, Some(200))]);
    let answered = &redirected.steps[0].response_headers;
    assert_eq!(value(answered, "location"), Some(target));
    assert_eq!(value(answered, "set-cookie"), Some("[redacted]"));

    for (url, kind, size) in [
        ("/api/binary", "image/png", 3),
        ("/api/upload", "multipart/form-data", 0),
    ] {
        let d = details(c, &tab, url).await;
        let body = d.steps[0].body.as_ref().unwrap();
        assert_eq!((&body.text, &body.fields), (&None, &None), "{url}");
        assert!(body.content_type.as_ref().unwrap().starts_with(kind));
        assert!(body.size.unwrap() >= size, "{body:?}");
    }
    let long = details(c, &tab, "/api/long").await;
    let long_body = long.steps[0].body.as_ref().unwrap();
    assert!(long_body.truncated);
    assert_eq!(long_body.size, Some(70_000));
    assert_eq!(long_body.text.as_ref().unwrap().len(), 64 << 10);
    let cut = c
        .inspect()
        .request_details(&tab, &long.id, Some(10))
        .await
        .unwrap();
    let cut = cut.steps[0].body.clone().unwrap();
    assert_eq!(
        (cut.text.unwrap().as_str(), cut.truncated),
        ("xxxxxxxxxx", true)
    );

    let all = everything(c, &tab).await;
    for hidden in ["fixture-", "47114711"] {
        assert_hidden(&all, hidden);
    }
    assert!(all.contains("refresh_token"), "names stay");

    // A hidden value cannot be searched for, nor guessed letter by letter.
    for guess in ["fixture-query-key", "api_key=f"] {
        let filter = NetworkFilter {
            url_contains: Some(guess),
            ..Default::default()
        };
        assert_eq!(
            c.inspect().network(&tab, filter).await.unwrap().requests,
            []
        );
    }
    let unknown = c
        .inspect()
        .request_details(&tab, "none", None)
        .await
        .unwrap_err();
    assert_eq!(unknown.code(), Some(ErrorCode::UnknownRequest));
    let other = c.open_tab(None).await.unwrap();
    let foreign = c.inspect().request_details(&other, &json.id, None).await;
    assert_eq!(foreign.unwrap_err().code(), Some(ErrorCode::UnknownRequest));
}

#[tokio::test]
async fn typed_passwords_and_workflow_secrets_never_show() {
    let (mut service, base) = (Service::start().await, api().await);
    let c = &mut service.client;
    let tab = c.open_tab(Some(&base)).await.unwrap();
    until_title(c, &tab, "Sent").await;
    let fill = |selector: &str, text| Step::Fill {
        target: Target::Selector(selector.into()),
        text,
    };
    let click = |selector: &str| Step::Click {
        target: Target::Selector(selector.into()),
    };
    let report = c
        .automation()
        .workflow_with_secrets(
            &tab,
            [
                fill("#note", Text::Secret("s".into())),
                fill("form [type=password]", Text::Plain(PASSWORD.into())),
                click("button[onclick]"),
            ],
            [("s".into(), SecretValue(SECRET.into()))].into(),
        )
        .await
        .unwrap();
    assert_eq!(report.failed, None, "{report:?}");
    until_title(c, &tab, "Fields sent").await;
    let echo = details(c, &tab, "/api/echo").await;
    assert_eq!(value(&echo.steps[0].query, "w"), Some("[secret]"));
    let sent = body(&echo.steps[0]);
    assert_eq!(
        (&sent["word"], &sent["note"]),
        (&"[secret]".into(), &"[secret]".into())
    );
    let answered = c
        .inspect()
        .response_body(&tab, &echo.id, None)
        .await
        .unwrap();
    let answered = answered.text.unwrap().text;
    assert!(answered.contains("kept-echo"), "{answered}");

    // Typed key by key into a field the page sends on every key: its starts
    // are hidden from the fourth letter on.
    c.automation()
        .workflow(&tab, [click("#rated")])
        .await
        .unwrap();
    for key in ["q", "z", "x", "j", "k", "v"] {
        c.press(&tab, None, key).await.unwrap();
    }
    let filter = NetworkFilter {
        url_contains: Some("/api/rate"),
        ..Default::default()
    };
    let deadline = Instant::now() + Duration::from_secs(20);
    let rated = loop {
        let log = c.inspect().network(&tab, filter).await.unwrap();
        if log.requests.len() == 6 {
            break log.requests;
        }
        assert!(Instant::now() < deadline, "{log:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    for r in &rated[3..] {
        assert_eq!(r.url, format!("{base}/api/rate?w=[secret]&v=1"));
    }
    let before = everything(c, &tab).await;

    // The form leaves the page, and the POST is answered with a redirect:
    // its body stays readable, under the same id as the page that came.
    let submit = [click("form button")];
    c.automation().workflow(&tab, submit).await.unwrap();
    let form = details(c, &tab, "/api/form").await;
    let posted = &form.steps[0];
    assert_eq!((posted.method.as_str(), posted.status), ("POST", Some(303)));
    assert_eq!(form.steps[1].url, format!("{base}/api/done"));
    let fields = posted.body.as_ref().unwrap().fields.as_ref().unwrap();
    let fields: Vec<_> = fields.iter().map(|f| (&*f.name, &*f.value)).collect();
    assert_eq!(fields, [("user", "ada"), ("field7", "[secret]")]);

    // No piece of either value, however it was encoded.
    let all = before + &everything(c, &tab).await;
    for piece in [
        "w&rd",
        "w%26rd",
        "w\\u0026rd",
        "rd+1",
        "rd%2B1",
        "flow",
        "ss/",
        "ss\\/",
        "ss%2F",
    ] {
        assert_hidden(&all, piece);
    }
}
