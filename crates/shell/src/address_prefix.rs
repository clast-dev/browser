//! Address-bar prefixes and their short forms, and the keywords of the
//! person's search engines.

use std::sync::Arc;

use crate::search_engines::{Engine, Fields};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Prefix {
    Chromium,
    WebKit,
    Settings,
    /// A search engine's keyword, followed by a space instead of a colon.
    Search(Arc<Fields>),
}

pub(crate) const LIST_TITLE: &str = "Address bar prefixes";
pub(crate) const LIST_HINT: &str = "Choose an engine for a new tab or search Settings.";

impl Prefix {
    /// The prefixes everyone has.
    pub const ALL: [Self; 3] = [Self::Chromium, Self::WebKit, Self::Settings];

    pub fn spellings(&self) -> &'static [&'static str] {
        match self {
            Self::Chromium => &["chrome:", "ch:"],
            Self::WebKit => &["webkit:", "wk:"],
            Self::Settings => &["settings:", "set:"],
            Self::Search(_) => &[],
        }
    }

    pub fn label(&self) -> &str {
        match self {
            Self::Search(engine) => &engine.keyword,
            prefix => prefix.spellings()[0],
        }
    }

    /// What the accepted prefix shows in the address field.
    pub fn chip(&self) -> &str {
        match self {
            Self::Search(engine) => &engine.name,
            prefix => prefix.label(),
        }
    }

    pub fn description(&self) -> String {
        match self {
            Self::Chromium => "Open a new Chromium tab".into(),
            Self::WebKit => "Open a new WebKit tab".into(),
            Self::Settings => "Search only settings".into(),
            Self::Search(engine) => format!("Search {}", engine.name),
        }
    }
}

/// The prefix `text` starts with and what follows it. A keyword of
/// `engines` counts once a query follows; alone it is an ordinary word.
pub fn parse<'a>(text: &'a str, engines: &[Engine]) -> Option<(Prefix, &'a str)> {
    let text = text.trim_start();
    if let Some((word, query)) = text.split_once(char::is_whitespace)
        && !query.trim().is_empty()
        && let Some(engine) = with_keyword(engines, word)
    {
        return Some((engine, query.trim()));
    }
    let (name, rest) = text.split_once(':')?;
    // A URL scheme keeps its own meaning, even if the name is a prefix.
    if rest.starts_with("//") {
        return None;
    }
    let token = &text[..=name.len()];
    let prefix = Prefix::ALL.into_iter().find(|prefix| {
        prefix
            .spellings()
            .iter()
            .any(|name| name.eq_ignore_ascii_case(token))
    })?;
    Some((prefix, rest.trim()))
}

fn with_keyword(engines: &[Engine], word: &str) -> Option<Prefix> {
    let word = word.to_lowercase();
    engines
        .iter()
        .find(|engine| !word.is_empty() && engine.fields.keyword.to_lowercase() == word)
        .map(|engine| Prefix::Search(Arc::new(engine.fields.clone())))
}

pub fn offer(text: &str, engines: &[Engine]) -> Option<Prefix> {
    let text = text.trim_start().to_lowercase();
    if let Some(engine) = with_keyword(engines, &text) {
        return Some(engine);
    }
    // One letter starts too many addresses to put a prefix above them.
    if text.chars().count() < 2 || text.ends_with(':') {
        return None;
    }
    let keyword = || {
        engines
            .iter()
            .find(|engine| engine.fields.keyword.to_lowercase().starts_with(&text))
            .map(|engine| Prefix::Search(Arc::new(engine.fields.clone())))
    };
    Prefix::ALL
        .into_iter()
        .find(|prefix| {
            prefix
                .spellings()
                .iter()
                .any(|name| name.starts_with(&text))
        })
        .or_else(keyword)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_both_spellings_ignoring_case_and_keeps_the_rest() {
        for prefix in Prefix::ALL {
            for name in prefix.spellings() {
                assert_eq!(
                    parse(
                        &format!("  {} example.com/path?a:b  ", name.to_uppercase()),
                        &[]
                    ),
                    Some((prefix.clone(), "example.com/path?a:b"))
                );
                assert_eq!(parse(name, &[]), Some((prefix.clone(), "")));
                assert_eq!(parse(&format!("{name}//host"), &[]), None);
            }
        }
        assert_eq!(
            parse("ch:example.com", &[]),
            Some((Prefix::Chromium, "example.com"))
        );
        assert_eq!(parse("ch: //host", &[]), Some((Prefix::Chromium, "//host")));
        for text in [
            "chrome://version",
            "https://example.com",
            "ff: news",
            "set the table",
        ] {
            assert_eq!(parse(text, &[]), None, "{text}");
        }
    }

    #[test]
    fn offers_partial_prefixes_without_eating_ordinary_words() {
        assert_eq!(offer("CH", &[]), Some(Prefix::Chromium));
        assert_eq!(offer("wk", &[]), Some(Prefix::WebKit));
        assert_eq!(offer("sett", &[]), Some(Prefix::Settings));
        for text in [
            "",
            "c",
            "ch:",
            "set ",
            "set the table",
            "chrome://version",
            "Firefox",
        ] {
            assert_eq!(offer(text, &[]), None, "{text}");
        }
    }

    fn engine(name: &str, keyword: &str) -> Engine {
        Engine {
            fields: Fields {
                name: name.into(),
                url: "https://search.example/?q=%s".into(),
                keyword: keyword.into(),
                suggest: String::new(),
            },
            state: crate::search_engines::State::Active,
        }
    }

    #[test]
    fn a_keyword_needs_a_query_and_leaves_other_text_alone() {
        let engines = [engine("Videos", "yt"), engine("No keyword", "")];
        let parsed = |text| parse(text, &engines).map(|(p, rest)| (p.chip().to_owned(), rest));
        assert_eq!(
            parsed(" YT  cats and: dogs "),
            Some(("Videos".into(), "cats and: dogs"))
        );
        for text in [
            "yt",
            "yt ",
            "ytcats",
            "cats yt",
            " cats",
            "yt.example/a b",
            "",
        ] {
            assert_eq!(parsed(text), None, "{text:?}");
        }
        assert_eq!(
            parse("ch: yt cats", &engines),
            Some((Prefix::Chromium, "yt cats"))
        );
    }

    #[test]
    fn a_keyword_is_offered_whole_at_any_length_and_in_part_from_two_letters() {
        let engines = [
            engine("Wiki", "w"),
            engine("Videos", "video"),
            engine("Chess", "che"),
        ];
        let offered = |text| offer(text, &engines).map(|prefix| prefix.chip().to_owned());
        assert_eq!(offered("W").as_deref(), Some("Wiki"));
        assert_eq!(offered("v"), None);
        assert_eq!(offered("vi").as_deref(), Some("Videos"));
        assert_eq!(offered("ch").as_deref(), Some("chrome:"));
        assert_eq!(offered("che").as_deref(), Some("Chess"));
        assert_eq!(offered("w "), None);
        assert_eq!(offered(""), None);
    }
}
