//! Address-bar suggestions (#99): open tabs, the person's history ranked by
//! visit count and recency, and the search engine's own suggestions.
//!
//! Only text that classifies as a query reaches the engine, after
//! [`DEBOUNCE`], and a newer request cancels the older one. A custom
//! template without a suggestions address of its own and
//! `search.suggest = "off"` keep everything local.

use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use clast_browser_sdk::settings::{self, Key};
use clast_browser_sdk::{HistoryEntry, Tab};
use tokio::runtime::Handle;
use tokio::task::{AbortHandle, JoinHandle};

use crate::address_prefix::{self, Prefix};
use crate::search::{Class, classify, search_url};
use crate::search_engines::Engines;

/// How long typing must pause before the engine is asked.
pub const DEBOUNCE: Duration = Duration::from_millis(150);
/// A suggestion that has not arrived by then is dropped.
const REMOTE_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_REMOTE_BODY: u64 = 64 * 1024;
/// Longer text, such as a pasted document, stays local.
pub const MAX_QUERY_CHARS: usize = 100;
pub const MAX_TABS: usize = 3;
pub const MAX_HISTORY: usize = 5;
pub const MAX_SEARCHES: usize = 4;
pub const MAX_SETTINGS: usize = 3;
/// A visit counts half as much after two weeks.
const HALF_LIFE_MS: f64 = 14.0 * 24.0 * 60.0 * 60.0 * 1000.0;

/// An open tab, as the address bar offers it.
#[derive(Clone, Copy, Debug)]
pub struct OpenTab<'a> {
    pub tab: &'a Tab,
    pub url: &'a str,
    pub title: &'a str,
}

/// A setting that matched the typed text. The UI owns its settings index,
/// so `S` is its entry; `title_hit` puts it ahead of tabs and history.
#[derive(Clone, Debug)]
pub struct SettingHit<S> {
    pub entry: S,
    pub title_hit: bool,
}

/// `S` is the UI's settings entry, as [`SettingHit`] carries it.
#[derive(Clone, Debug, PartialEq)]
pub enum Suggestion<S> {
    /// An open tab, to switch to.
    Tab {
        tab: Tab,
        title: String,
        url: String,
    },
    /// A page from the person's history.
    History {
        title: String,
        url: String,
    },
    /// A query the engine suggested, with its results page.
    Search {
        query: String,
        url: String,
    },
    Setting {
        entry: S,
        checked: Option<bool>,
    },
    Prefix(Prefix),
}

/// Settings with title hits lead. Other settings follow matching tabs
/// and history, ahead of the engine's queries. `settings` finds the
/// settings that match a text, best first.
#[allow(clippy::too_many_arguments)]
pub fn merge<S>(
    text: &str,
    tabs: &[OpenTab],
    active: Option<&Tab>,
    history: &[HistoryEntry],
    remote: &[String],
    engines: &Engines,
    now_ms: u64,
    settings: impl Fn(&str) -> Vec<SettingHit<S>>,
) -> Vec<Suggestion<S>> {
    if let Some((prefix, text)) = address_prefix::parse(text, &engines.active) {
        return prefixed(&prefix, text, remote, settings);
    }
    let needle = text.trim().to_lowercase();
    if needle.is_empty() {
        return Vec::new();
    }
    let matches = |url: &str, title: &str| {
        url.to_lowercase().contains(&needle) || title.to_lowercase().contains(&needle)
    };
    let mut out: Vec<Suggestion<S>> = tabs
        .iter()
        .filter(|tab| Some(tab.tab) != active && tab.url != "about:blank")
        .filter(|tab| matches(tab.url, tab.title))
        .take(MAX_TABS)
        .map(|tab| Suggestion::Tab {
            tab: tab.tab.clone(),
            title: tab.title.to_owned(),
            url: tab.url.to_owned(),
        })
        .collect();
    // A page offered as a tab, or shown in the active one, is not repeated.
    let shown: Vec<&str> = tabs
        .iter()
        .filter(|tab| Some(tab.tab) == active)
        .map(|tab| tab.url)
        .chain(out.iter().filter_map(|suggestion| match suggestion {
            Suggestion::Tab { url, .. } => Some(url.as_str()),
            _ => None,
        }))
        .collect();
    let history: Vec<_> = rank_history(history, now_ms)
        .into_iter()
        .filter(|(url, title)| matches(url, title))
        .filter(|(url, _)| !shown.contains(&url.as_str()))
        .collect();
    out.extend(
        history
            .into_iter()
            .take(MAX_HISTORY)
            .map(|(url, title)| Suggestion::History { title, url }),
    );
    for (index, hit) in settings(text).into_iter().take(MAX_SETTINGS).enumerate() {
        let row = Suggestion::Setting {
            entry: hit.entry,
            checked: None,
        };
        if hit.title_hit {
            out.insert(index, row);
        } else {
            out.push(row);
        }
    }
    if let Some(prefix) = address_prefix::offer(text, &engines.active) {
        out.insert(0, Suggestion::Prefix(prefix));
    }
    out.extend(searches(text, remote, &engines.default));
    out
}

/// The queries an engine suggested for `text`, without repeats.
fn searches<S>(text: &str, remote: &[String], engine: &str) -> impl Iterator<Item = Suggestion<S>> {
    let mut queries: Vec<&str> = Vec::new();
    for query in remote.iter().map(|query| query.trim()) {
        if !query.is_empty()
            && !query.eq_ignore_ascii_case(text.trim())
            && !queries.iter().any(|seen| seen.eq_ignore_ascii_case(query))
        {
            queries.push(query);
        }
    }
    queries
        .into_iter()
        .take(MAX_SEARCHES)
        .map(move |query| Suggestion::Search {
            query: query.to_owned(),
            url: search_url(engine, query),
        })
}

/// The rows for text after `prefix`; `settings` as in [`merge`].
pub fn prefixed<S>(
    prefix: &Prefix,
    text: &str,
    remote: &[String],
    settings: impl Fn(&str) -> Vec<SettingHit<S>>,
) -> Vec<Suggestion<S>> {
    match prefix {
        Prefix::Chromium | Prefix::WebKit => Vec::new(),
        Prefix::Settings => settings(text)
            .into_iter()
            .map(|hit| Suggestion::Setting {
                entry: hit.entry,
                checked: None,
            })
            .collect(),
        Prefix::Search(engine) => searches(text, remote, &engine.url).collect(),
    }
}

/// The person's pages, best first: each visit adds a weight that halves
/// every two weeks, so frequent and recent pages lead. Agent entries are
/// left out. Each page keeps its newest non-empty title.
fn rank_history(entries: &[HistoryEntry], now_ms: u64) -> Vec<(String, String)> {
    struct Page<'a> {
        score: f64,
        last: u64,
        titled: u64,
        title: &'a str,
    }
    let mut pages: HashMap<&str, Page> = HashMap::new();
    for entry in entries.iter().filter(|entry| entry.agent.is_none()) {
        let age = now_ms.saturating_sub(entry.at) as f64;
        let weight = 0.5_f64.powf(age / HALF_LIFE_MS);
        let page = pages.entry(&entry.url).or_insert(Page {
            score: 0.0,
            last: 0,
            titled: 0,
            title: "",
        });
        page.score += weight;
        page.last = page.last.max(entry.at);
        if !entry.title.is_empty() && entry.at >= page.titled {
            page.titled = entry.at;
            page.title = &entry.title;
        }
    }
    let mut ranked: Vec<_> = pages.into_iter().collect();
    ranked.sort_by(|(a_url, a), (b_url, b)| {
        b.score
            .total_cmp(&a.score)
            .then(b.last.cmp(&a.last))
            .then(a_url.cmp(b_url))
    });
    ranked
        .into_iter()
        .map(|(url, page)| (url.to_owned(), page.title.to_owned()))
        .collect()
}

/// Where the engine that answers `prefix`, or the default without one, gives
/// suggestions. Text with a prefix never reaches the default engine.
pub fn suggestions_template(
    engines: &Engines,
    prefix: Option<&Prefix>,
    suggest: bool,
) -> Option<String> {
    let own = |template: &str| (suggest && !template.is_empty()).then(|| template.to_owned());
    match prefix {
        Some(Prefix::Search(engine)) => own(&engine.suggest),
        Some(_) => None,
        None => endpoint(&engines.default, suggest)
            .map(str::to_owned)
            .or_else(|| own(&engines.active_default()?.suggest)),
    }
}

/// A preset's OpenSearch suggestions endpoint, with `%s` for the query;
/// `None` for a custom template or with suggestions off.
pub fn endpoint(engine: &str, suggest: bool) -> Option<&'static str> {
    if !suggest {
        return None;
    }
    Some(match engine {
        "google" => "https://suggestqueries.google.com/complete/search?client=firefox&q=%s",
        "duckduckgo" => "https://duckduckgo.com/ac/?q=%s&type=list",
        "bing" => "https://api.bing.com/osjson.aspx?query=%s",
        "brave" => "https://search.brave.com/api/suggest?q=%s",
        "kagi" => "https://kagi.com/api/autosuggest?q=%s",
        "ecosia" => "https://ac.ecosia.org/autocomplete?q=%s&type=list",
        _ => return None,
    })
}

/// `search.suggest` as `settings.toml` sets it, read when typing starts so
/// a change applies at once; the default (on) without a readable file.
pub fn suggestions_on(state_dir: Option<&Path>) -> bool {
    state_dir
        .and_then(|dir| settings::File::read(dir).ok())
        .and_then(|file| settings::resolve(Key::SearchSuggest, None, None, &file).ok())
        .map_or_else(
            || Key::SearchSuggest.default_text().to_owned(),
            |(setting, _)| setting.value,
        )
        == "on"
}

/// The queries of an OpenSearch JSON reply, `["text", ["q1", "q2", …]]`;
/// nothing for any other shape.
pub fn parse_opensearch(body: &str) -> Vec<String> {
    let Ok(serde_json::Value::Array(reply)) = serde_json::from_str(body) else {
        return Vec::new();
    };
    reply
        .get(1)
        .and_then(serde_json::Value::as_array)
        .map(|queries| {
            queries
                .iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// Asks the engine for suggestions, one request at a time.
pub struct Remote {
    template: Option<String>,
    runtime: Handle,
    agent: ureq::Agent,
    pending: Option<AbortHandle>,
}

impl Remote {
    /// `template` is an [`endpoint`], or `None` to stay local; tests pass
    /// a local server's. Requests run on `runtime`, which must outlive
    /// this, so a caller without a tokio context (the GPUI thread) passes
    /// the handle of a runtime it keeps.
    pub fn new(template: Option<String>, runtime: Handle) -> Self {
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(REMOTE_TIMEOUT))
            // The query stays with the preset's own host.
            .max_redirects(0)
            .build()
            .into();
        Self {
            template,
            runtime,
            agent,
            pending: None,
        }
    }

    /// Cancels the previous request. For a query of at most
    /// [`MAX_QUERY_CHARS`] on one line, asks the engine after [`DEBOUNCE`]
    /// and resolves to its suggestions, empty on any failure; `None` when
    /// nothing is asked. A request cancelled by a newer one or by
    /// [`Remote::cancel`] resolves to a cancelled `JoinError`: during the
    /// debounce nothing is sent, and once sent its reply is dropped.
    pub fn request(&mut self, text: &str) -> Option<JoinHandle<Vec<String>>> {
        self.cancel();
        let template = self.template.as_deref()?;
        let text = text.trim();
        if classify(text) != Class::Query
            || text.contains(['\n', '\r'])
            || text.chars().count() > MAX_QUERY_CHARS
        {
            return None;
        }
        let url = search_url(template, text);
        let agent = self.agent.clone();
        let task = self.runtime.spawn(async move {
            tokio::time::sleep(DEBOUNCE).await;
            tokio::task::spawn_blocking(move || fetch(&agent, &url))
                .await
                .unwrap_or_default()
        });
        self.pending = Some(task.abort_handle());
        Some(task)
    }

    pub fn cancel(&mut self) {
        if let Some(pending) = self.pending.take() {
            pending.abort();
        }
    }
}

impl Drop for Remote {
    fn drop(&mut self) {
        self.cancel();
    }
}

fn fetch(agent: &ureq::Agent, url: &str) -> Vec<String> {
    agent
        .get(url)
        .call()
        .ok()
        .and_then(|reply| {
            reply
                .into_body()
                .with_config()
                .limit(MAX_REMOTE_BODY)
                .read_to_string()
                .ok()
        })
        .map(|body| parse_opensearch(&body))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    use super::*;

    #[test]
    fn opensearch_replies_parse_and_anything_else_is_empty() {
        assert_eq!(
            parse_opensearch(r#"["rust",["rust book","rust lang",3]]"#),
            ["rust book", "rust lang"]
        );
        assert!(parse_opensearch(r#"{"q":"rust"}"#).is_empty());
        assert!(parse_opensearch(r#"["rust"]"#).is_empty());
        assert!(parse_opensearch("not json").is_empty());
    }

    #[test]
    fn only_presets_with_suggestions_on_have_an_endpoint() {
        for engine in settings::SEARCH_ENGINES {
            let template = endpoint(engine, true).unwrap_or_else(|| panic!("{engine}"));
            assert!(template.starts_with("https://") && template.contains("%s"));
            assert_eq!(endpoint(engine, false), None);
        }
        assert_eq!(endpoint("https://search.example/?q=%s", true), None);
    }

    #[test]
    fn the_suggest_setting_comes_from_the_settings_file() {
        let dir = tempfile::tempdir().unwrap();
        assert!(suggestions_on(None));
        assert!(suggestions_on(Some(dir.path())));
        settings::set(dir.path(), "search.suggest", "off").unwrap();
        assert!(!suggestions_on(Some(dir.path())));
    }

    /// A suggestions endpoint that records each request's query and
    /// answers `["q", ["q one", "q two"]]`.
    fn fake_engine() -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let template = format!("http://{}/ac?q=%s", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut line = String::new();
                if BufReader::new(&stream).read_line(&mut line).is_err() {
                    continue;
                }
                let target = line.split(' ').nth(1).unwrap_or_default();
                let query = url::Url::parse(&format!("http://x{target}"))
                    .ok()
                    .and_then(|url| {
                        url.query_pairs()
                            .find(|(key, _)| key == "q")
                            .map(|(_, value)| value.into_owned())
                    })
                    .unwrap_or_default();
                log.lock().unwrap().push(query.clone());
                let body =
                    serde_json::json!([query, [format!("{query} one"), format!("{query} two")]])
                        .to_string();
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        (template, seen)
    }

    #[tokio::test]
    async fn a_query_reaches_the_engine_once_typing_pauses() {
        let (template, seen) = fake_engine();
        let mut remote = Remote::new(Some(template), Handle::current());
        let first = remote.request("ru").unwrap();
        let second = remote.request("rus").unwrap();
        let last = remote.request("rust lang").unwrap();
        assert!(first.await.unwrap_err().is_cancelled());
        assert!(second.await.unwrap_err().is_cancelled());
        assert_eq!(last.await.unwrap(), ["rust lang one", "rust lang two"]);
        assert_eq!(*seen.lock().unwrap(), ["rust lang"]);
    }

    #[tokio::test]
    async fn addresses_invalid_addresses_and_local_settings_ask_nothing() {
        let (template, seen) = fake_engine();
        let mut remote = Remote::new(Some(template.clone()), Handle::current());
        for text in [
            "example.com",
            "localhost:3000",
            "https://example.com/private?token=1",
            "file:///etc/passwd",
            "https://exa mple.com",
            "",
            "two\nlines",
            &"long ".repeat(MAX_QUERY_CHARS),
        ] {
            assert!(remote.request(text).is_none(), "{text:?} was sent");
        }
        // `search.suggest = "off"` and a custom template have no endpoint.
        let mut off = Remote::new(endpoint("google", false).map(Into::into), Handle::current());
        assert!(off.request("rust").is_none());
        let mut custom = Remote::new(endpoint(&template, true).map(Into::into), Handle::current());
        assert!(custom.request("rust").is_none());
        // A query still goes out, so the server was listening throughout.
        assert_eq!(
            remote.request("rust").unwrap().await.unwrap(),
            ["rust one", "rust two"]
        );
        assert_eq!(*seen.lock().unwrap(), ["rust"]);
    }

    #[tokio::test]
    async fn an_unreachable_engine_suggests_nothing() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let template = format!("http://{}/ac?q=%s", listener.local_addr().unwrap());
        drop(listener);
        let mut remote = Remote::new(Some(template), Handle::current());
        assert!(remote.request("rust").unwrap().await.unwrap().is_empty());
    }
}
