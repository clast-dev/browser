//! Address-bar prefixes and their short forms.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Prefix {
    Chromium,
    WebKit,
    Settings,
}

pub(crate) const LIST_TITLE: &str = "Address bar prefixes";
pub(crate) const LIST_HINT: &str = "Choose an engine for a new tab or search Settings.";

impl Prefix {
    pub const ALL: [Self; 3] = [Self::Chromium, Self::WebKit, Self::Settings];

    pub fn spellings(self) -> [&'static str; 2] {
        match self {
            Self::Chromium => ["chrome:", "ch:"],
            Self::WebKit => ["webkit:", "wk:"],
            Self::Settings => ["settings:", "set:"],
        }
    }

    pub fn label(self) -> &'static str {
        self.spellings()[0]
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::Chromium => "Open a new Chromium tab",
            Self::WebKit => "Open a new WebKit tab",
            Self::Settings => "Search only settings",
        }
    }
}

pub fn parse(text: &str) -> Option<(Prefix, &str)> {
    let text = text.trim_start();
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

pub fn offer(text: &str) -> Option<Prefix> {
    let text = text.trim_start().to_ascii_lowercase();
    // One letter starts too many addresses to put a prefix above them.
    if text.chars().count() < 2 || text.ends_with(':') {
        return None;
    }
    Prefix::ALL.into_iter().find(|prefix| {
        prefix
            .spellings()
            .iter()
            .any(|name| name.starts_with(&text))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_both_spellings_ignoring_case_and_keeps_the_rest() {
        for prefix in Prefix::ALL {
            for name in prefix.spellings() {
                assert_eq!(
                    parse(&format!("  {} example.com/path?a:b  ", name.to_uppercase())),
                    Some((prefix, "example.com/path?a:b"))
                );
                assert_eq!(parse(name), Some((prefix, "")));
                assert_eq!(parse(&format!("{name}//host")), None);
            }
        }
        assert_eq!(
            parse("ch:example.com"),
            Some((Prefix::Chromium, "example.com"))
        );
        assert_eq!(parse("ch: //host"), Some((Prefix::Chromium, "//host")));
        for text in [
            "chrome://version",
            "https://example.com",
            "ff: news",
            "set the table",
        ] {
            assert_eq!(parse(text), None, "{text}");
        }
    }

    #[test]
    fn offers_partial_prefixes_without_eating_ordinary_words() {
        assert_eq!(offer("CH"), Some(Prefix::Chromium));
        assert_eq!(offer("wk"), Some(Prefix::WebKit));
        assert_eq!(offer("sett"), Some(Prefix::Settings));
        for text in [
            "",
            "c",
            "ch:",
            "set ",
            "set the table",
            "chrome://version",
            "Firefox",
        ] {
            assert_eq!(offer(text), None, "{text}");
        }
    }
}
