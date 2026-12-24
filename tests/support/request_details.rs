use std::time::{Duration, Instant};

use clast_browser_sdk::{
    Client, Level, NamedValue, NetworkFilter, NetworkRequest, RequestDetails, RequestStep, Tab,
};
#[path = "request_details_http.rs"]
mod http;

pub use http::api;

pub async fn until_title(c: &mut Client, tab: &Tab, title: &str) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while c.tab_info(tab).await.unwrap().title.text != title {
        if Instant::now() >= deadline {
            let unanswered = unanswered(c, tab).await;
            panic!("the title never was {title:?}: {unanswered}");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// What kept a page from its next request: its console errors, and the
/// requests that failed or still wait for an answer.
async fn unanswered(c: &mut Client, tab: &Tab) -> String {
    let limit = Duration::from_secs(5);
    let console = c.inspect().console(tab, Some(Level::Error));
    let errors = match tokio::time::timeout(limit, console).await {
        Ok(Ok(log)) => {
            let texts = log.messages.into_iter().map(|m| m.text.text);
            format!("{:?}", texts.collect::<Vec<_>>())
        }
        other => format!("unknown ({:?})", other.map(|r| r.err())),
    };
    let network = c.inspect().network(tab, NetworkFilter::default());
    let requests = match tokio::time::timeout(limit, network).await {
        Ok(Ok(log)) => {
            let open = |r: &NetworkRequest| r.failure.is_some() || r.status.is_none();
            let requests = log.requests.into_iter().filter(open);
            let lines = requests.map(|r| (r.method, r.url, r.failure));
            format!("{:?}", lines.collect::<Vec<_>>())
        }
        other => format!("unknown ({:?})", other.map(|r| r.err())),
    };
    format!("console errors {errors}, requests without an answer {requests}")
}

/// The finished request whose URL contains `url`.
pub async fn details(c: &mut Client, tab: &Tab, url: &str) -> RequestDetails {
    let filter = NetworkFilter {
        url_contains: Some(url),
        ..Default::default()
    };
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let log = c.inspect().network(tab, filter).await.unwrap();
        if let Some(r) = log.requests.first() {
            let d = c.inspect().request_details(tab, &r.id, None).await.unwrap();
            if d.timing.finished_ms.is_some() {
                return d;
            }
        }
        assert!(Instant::now() < deadline, "no finished request to {url}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

pub fn value<'a>(pairs: &'a [NamedValue], name: &str) -> Option<&'a str> {
    let pair = pairs.iter().find(|p| p.name.eq_ignore_ascii_case(name));
    pair.map(|p| p.value.as_str())
}

pub fn body(step: &RequestStep) -> serde_json::Value {
    let text = step.body.as_ref().unwrap().text.as_ref().unwrap();
    serde_json::from_str(text).unwrap()
}

pub fn assert_json(details: &RequestDetails) {
    let step = &details.steps[0];
    assert_eq!((step.method.as_str(), step.status), ("POST", Some(200)));
    assert_eq!(step.path, "/api/json");
    assert_eq!(value(&step.query, "page"), Some("2"));
    assert_eq!(value(&step.query, "api_key"), Some("[redacted]"));
    for name in ["Authorization", "x-session-token"] {
        assert_eq!(
            value(&step.request_headers, name),
            Some("[redacted]"),
            "{name}: {step:?}"
        );
    }
    let sent = body(step);
    assert_eq!(sent["search"], "shoes");
    assert_eq!(sent["user"]["accessToken"], "[redacted]");
    let inner = r#"{"secret":"[redacted]","kept":"kept-inner"}"#;
    assert_eq!(sent["inner"], inner);
}
