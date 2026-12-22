//! Address-bar suggestions: [`clast_browser_kit::suggest`] with the frame's
//! tabs and this shell's settings index.

use clast_browser_kit::suggest::{self as kit, OpenTab, SettingHit};
pub use clast_browser_kit::suggest::{
    DEBOUNCE, MAX_QUERY_CHARS, Remote, endpoint, parse_opensearch, suggestions_on,
    suggestions_template,
};
use clast_browser_sdk::{HistoryEntry, Tab};

use crate::FrameTab;
use crate::address_prefix::Prefix;
use crate::search_engines::Engines;
use crate::settings_search::{self, Entry};

pub type Suggestion = kit::Suggestion<&'static Entry>;

/// See [`kit::merge`].
pub fn merge(
    text: &str,
    tabs: &[FrameTab],
    active: Option<&Tab>,
    history: &[HistoryEntry],
    remote: &[String],
    engines: &Engines,
    now_ms: u64,
) -> Vec<Suggestion> {
    let tabs: Vec<OpenTab> = tabs
        .iter()
        .map(|tab| OpenTab {
            tab: &tab.tab,
            url: &tab.url,
            title: &tab.title,
        })
        .collect();
    kit::merge(
        text, &tabs, active, history, remote, engines, now_ms, settings,
    )
}

/// See [`kit::prefixed`].
pub fn prefixed(prefix: &Prefix, text: &str, remote: &[String]) -> Vec<Suggestion> {
    kit::prefixed(prefix, text, remote, settings)
}

fn settings(text: &str) -> Vec<SettingHit<&'static Entry>> {
    settings_search::find(text)
        .into_iter()
        .map(|hit| SettingHit {
            entry: hit.entry,
            title_hit: hit.title_hit,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use clast_browser_kit::search_engines::{Engine, Fields, State};
    use clast_browser_kit::suggest::{MAX_HISTORY, MAX_SEARCHES, MAX_SETTINGS, MAX_TABS};

    use super::*;
    use crate::address_prefix;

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
            app_grant: None,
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
