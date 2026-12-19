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

use crate::FrameTab;
use crate::address_prefix::{self, Prefix};
use crate::search::{Class, classify, search_url};
use crate::search_engines::Engines;
use crate::settings_search::{self, Entry};

/// How long typing must pause before the engine is asked.
pub const DEBOUNCE: Duration = Duration::from_millis(150);
/// A suggestion that has not arrived by then is dropped.
const REMOTE_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_REMOTE_BODY: u64 = 64 * 1024;
/// Longer text, such as a pasted document, stays local.
pub const MAX_QUERY_CHARS: usize = 100;
const MAX_TABS: usize = 3;
const MAX_HISTORY: usize = 5;
const MAX_SEARCHES: usize = 4;
const MAX_SETTINGS: usize = 3;
/// A visit counts half as much after two weeks.
const HALF_LIFE_MS: f64 = 14.0 * 24.0 * 60.0 * 60.0 * 1000.0;

#[derive(Clone, Debug, PartialEq)]
pub enum Suggestion {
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
        entry: &'static Entry,
        checked: Option<bool>,
    },
    Prefix(Prefix),
}

/// Settings with title hits lead. Other settings follow matching tabs
/// and history, ahead of the engine's queries.
pub fn merge(
    text: &str,
    tabs: &[FrameTab],
    active: Option<&Tab>,
    history: &[HistoryEntry],
    remote: &[String],
    engines: &Engines,
    now_ms: u64,
) -> Vec<Suggestion> {
    if let Some((prefix, text)) = address_prefix::parse(text, &engines.active) {
        return prefixed(&prefix, text, remote);
    }
    let needle = text.trim().to_lowercase();
    if needle.is_empty() {
        return Vec::new();
    }
    let matches = |url: &str, title: &str| {
        url.to_lowercase().contains(&needle) || title.to_lowercase().contains(&needle)
    };
    let mut out: Vec<Suggestion> = tabs
        .iter()
        .filter(|tab| Some(&tab.tab) != active && tab.url != "about:blank")
        .filter(|tab| matches(&tab.url, &tab.title))
        .take(MAX_TABS)
        .map(|tab| Suggestion::Tab {
            tab: tab.tab.clone(),
            title: tab.title.clone(),
            url: tab.url.clone(),
        })
        .collect();
    // A page offered as a tab, or shown in the active one, is not repeated.
    let shown: Vec<&str> = tabs
        .iter()
        .filter(|tab| Some(&tab.tab) == active)
        .map(|tab| tab.url.as_str())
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
    let settings = settings_search::find(text);
    for (index, hit) in settings.iter().take(MAX_SETTINGS).enumerate() {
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
fn searches(text: &str, remote: &[String], engine: &str) -> impl Iterator<Item = Suggestion> {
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

pub(crate) fn prefixed(prefix: &Prefix, text: &str, remote: &[String]) -> Vec<Suggestion> {
    match prefix {
        Prefix::Chromium | Prefix::WebKit => Vec::new(),
        Prefix::Settings => settings_search::find(text)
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
    use crate::search_engines::{Engine, Fields, State};

    fn google() -> Engines {
        Engines {
            default: "google".into(),
            active: Vec::new(),
        }
    }

    const DAY: u64 = 24 * 60 * 60 * 1000;
    const NOW: u64 = 1_000 * DAY;

    fn visit(url: &str, title: &str, at: u64) -> HistoryEntry {
        HistoryEntry {
            id: format!("{url}@{at}"),
            url: url.into(),
            title: title.into(),
            at,
            agent: None,
        }
    }

    fn tab(id: &str, url: &str, title: &str) -> FrameTab {
        FrameTab {
            tab: Tab(id.into()),
            url: url.into(),
            title: title.into(),
            can_go_back: false,
            can_go_forward: false,
            loading: false,
            held_by_you: false,
            notes_holder: None,
            agent: None,
            browser_loading: false,
            navigation_error: None,
        }
    }

    fn urls(suggestions: &[Suggestion]) -> Vec<&str> {
        suggestions
            .iter()
            .filter_map(|suggestion| match suggestion {
                Suggestion::Tab { url, .. }
                | Suggestion::History { url, .. }
                | Suggestion::Search { url, .. } => Some(url.as_str()),
                Suggestion::Setting { .. } | Suggestion::Prefix(_) => None,
            })
            .collect()
    }

    #[test]
    fn a_settings_prefix_limits_the_list_to_all_settings_matches() {
        let tabs = [tab("t1", "https://cursor.example/", "cursor")];
        let history = [visit("https://archive.example/", "cursor", NOW)];
        let remote = ["cursor example".to_owned()];
        let rows = merge(
            "settings: cursor",
            &tabs,
            None,
            &history,
            &remote,
            &google(),
            NOW,
        );
        assert!(rows.len() > MAX_SETTINGS);
        assert_eq!(rows.len(), settings_search::find("cursor").len());
        assert!(
            rows.iter()
                .all(|row| matches!(row, Suggestion::Setting { .. }))
        );
        assert_eq!(
            merge("ch", &tabs, None, &history, &remote, &google(), NOW).first(),
            Some(&Suggestion::Prefix(Prefix::Chromium))
        );
    }

    #[test]
    fn settings_title_hits_lead_but_other_hits_follow_tabs_and_history() {
        let tabs = [tab("t1", "https://frames.example/", "cursor fps")];
        let history = [visit("https://archive.example/", "cursor fps", NOW)];
        let merge_for = |text| {
            merge(
                text,
                &tabs,
                None,
                &history,
                &["headlines".into()],
                &google(),
                NOW,
            )
        };
        assert!(matches!(
            merge_for("frames").first(),
            Some(Suggestion::Setting { entry, .. })
                if entry.title == "Frames a second for a watched tab"
        ));
        assert!(matches!(
            merge_for("cursor fps").as_slice(),
            [
                Suggestion::Tab { .. },
                Suggestion::History { .. },
                Suggestion::Setting { .. },
                ..
            ]
        ));
        for text in ["news", "weather berlin"] {
            assert!(matches!(
                merge_for(text).as_slice(),
                [Suggestion::Search { .. }]
            ));
        }
        assert_eq!(
            merge_for("cursor")
                .iter()
                .filter(|row| matches!(row, Suggestion::Setting { .. }))
                .count(),
            MAX_SETTINGS
        );
    }

    #[test]
    fn history_ranks_by_visit_count_and_recency() {
        let history = [
            // Three old visits: weight 3 × 0.5^(60/14), about 0.15.
            visit("https://old.example/", "Rust old", NOW - 60 * DAY),
            visit("https://old.example/", "Rust old", NOW - 61 * DAY),
            visit("https://old.example/", "Rust old", NOW - 62 * DAY),
            // One visit today: weight 1.
            visit("https://new.example/", "Rust new", NOW),
            // Two visits this week beat one today.
            visit("https://often.example/", "Rust often", NOW - DAY),
            visit("https://often.example/", "Rust often", NOW - 2 * DAY),
        ];
        let got = merge("rust", &[], None, &history, &[], &google(), NOW);
        assert_eq!(
            urls(&got),
            [
                "https://often.example/",
                "https://new.example/",
                "https://old.example/"
            ]
        );
    }

    #[test]
    fn history_keeps_person_entries_that_match_with_their_newest_title() {
        let mut agent = visit("https://agent.example/", "Rust by an agent", NOW);
        agent.agent = Some("s1".into());
        let history = [
            agent,
            visit("https://docs.rs/", "Old title", NOW - DAY),
            visit("https://docs.rs/", "Docs for Rust", NOW),
            visit("https://elsewhere.example/", "Python", NOW),
        ];
        let got = merge("RUST", &[], None, &history, &[], &google(), NOW);
        assert_eq!(
            got,
            [Suggestion::History {
                title: "Docs for Rust".into(),
                url: "https://docs.rs/".into()
            }]
        );
    }

    #[test]
    fn tabs_lead_history_follows_and_engine_queries_come_last() {
        let tabs = [
            tab("t1", "https://rust-lang.org/", "Rust"),
            tab("t2", "https://docs.rs/", "Docs"),
            tab("t3", "about:blank", "rust"),
        ];
        let history = [
            visit("https://rust-lang.org/", "Rust", NOW),
            visit("https://blog.rust-lang.org/", "Blog", NOW),
        ];
        let remote = [
            "rust".to_owned(),
            "rust book".to_owned(),
            "Rust Book".to_owned(),
            " ".to_owned(),
        ];
        let got = merge(
            "rust",
            &tabs,
            Some(&Tab("t2".into())),
            &history,
            &remote,
            &Engines {
                default: "duckduckgo".into(),
                active: Vec::new(),
            },
            NOW,
        );
        assert_eq!(
            got,
            [
                Suggestion::Tab {
                    tab: Tab("t1".into()),
                    title: "Rust".into(),
                    url: "https://rust-lang.org/".into()
                },
                Suggestion::History {
                    title: "Blog".into(),
                    url: "https://blog.rust-lang.org/".into()
                },
                Suggestion::Search {
                    query: "rust book".into(),
                    url: "https://duckduckgo.com/?q=rust%20book".into()
                },
            ]
        );
    }

    #[test]
    fn history_repeats_only_tabs_left_out_by_the_cap() {
        let tabs: Vec<_> = (0..=MAX_TABS)
            .map(|n| tab(&format!("t{n}"), &format!("https://t{n}.example/"), "rust"))
            .collect();
        let history: Vec<_> = (0..=MAX_TABS)
            .map(|n| visit(&format!("https://t{n}.example/"), "rust", NOW))
            .collect();
        // t0 is active and t1..t3 are offered as tabs, so only t4's page
        // is left for history.
        let active = Tab("t0".into());
        let tabs = [tabs, vec![tab("t4", "https://t4.example/", "rust")]].concat();
        let history = [history, vec![visit("https://t4.example/", "rust", NOW)]].concat();
        let got = merge("rust", &tabs, Some(&active), &history, &[], &google(), NOW);
        assert_eq!(
            urls(&got),
            [
                "https://t1.example/",
                "https://t2.example/",
                "https://t3.example/",
                "https://t4.example/"
            ]
        );
        assert!(matches!(got[MAX_TABS], Suggestion::History { .. }));
    }

    #[test]
    fn a_later_visit_without_a_title_keeps_the_earlier_title() {
        let history = [
            visit("https://docs.rs/", "", NOW),
            visit("https://docs.rs/", "Docs", NOW - DAY),
        ];
        let got = merge("docs", &[], None, &history, &[], &google(), NOW);
        assert_eq!(
            got,
            [Suggestion::History {
                title: "Docs".into(),
                url: "https://docs.rs/".into()
            }]
        );
    }

    #[test]
    fn each_source_is_capped_and_blank_text_suggests_nothing() {
        let history: Vec<_> = (0..20)
            .map(|n| visit(&format!("https://p{n}.example/"), "page", NOW))
            .collect();
        let remote: Vec<_> = (0..20).map(|n| format!("page {n}")).collect();
        let got = merge("page", &[], None, &history, &remote, &google(), NOW);
        assert_eq!(urls(&got).len(), MAX_HISTORY + MAX_SEARCHES);
        assert_eq!(got.len(), MAX_HISTORY + MAX_SEARCHES + MAX_SETTINGS);
        assert!(merge("  ", &[], None, &history, &remote, &google(), NOW).is_empty());
    }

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

    #[test]
    fn a_keyword_search_stays_with_its_engine() {
        let engine = |name: &str, keyword: &str, suggest: &str| Engine {
            fields: Fields {
                name: name.into(),
                url: format!("https://{name}.example/?q=%s"),
                keyword: keyword.into(),
                suggest: suggest.into(),
            },
            state: State::Active,
        };
        let ask = "https://videos.example/suggest?q=%s";
        let mut engines = Engines {
            default: "google".into(),
            active: vec![engine("videos", "yt", ask), engine("wiki", "w", "")],
        };
        let template = |engines: &Engines, text: &str, on| {
            let prefix = address_prefix::parse(text, &engines.active);
            suggestions_template(engines, prefix.as_ref().map(|(prefix, _)| prefix), on)
        };
        assert_eq!(template(&engines, "yt cats", true).as_deref(), Some(ask));
        assert_eq!(template(&engines, "yt cats", false), None);
        assert_eq!(template(&engines, "w cats", true), None);
        assert_eq!(template(&engines, "ch: cats", true), None);
        assert_eq!(
            template(&engines, "cats", true).as_deref(),
            endpoint("google", true)
        );
        let history = [visit("https://archive.example/", "yt cats", NOW)];
        let remote = ["cats".to_owned(), "cats and dogs".to_owned()];
        assert_eq!(
            urls(&merge(
                "yt cats",
                &[],
                None,
                &history,
                &remote,
                &engines,
                NOW
            )),
            ["https://videos.example/?q=cats%20and%20dogs"]
        );
        assert!(matches!(
            merge("yt", &[], None, &[], &[], &engines, NOW).first(),
            Some(Suggestion::Prefix(Prefix::Search(_)))
        ));

        // A custom default asks its own suggestions address.
        engines.default = "https://videos.example/?q=%s".into();
        assert_eq!(template(&engines, "cats", true).as_deref(), Some(ask));
        engines.default = "https://wiki.example/?q=%s".into();
        assert_eq!(template(&engines, "cats", true), None);
    }
}
