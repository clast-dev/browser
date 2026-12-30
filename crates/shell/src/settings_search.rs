//! Search both the settings view and the address bar by the same row labels.

use std::sync::LazyLock;

use clast_browser_cursor::Settings as CursorSettings;
use clast_browser_sdk::settings::Key;

use crate::address_prefix;
use crate::settings::{self, Section};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    Key(Key),
    AgentApps,
    Login,
    InterfaceSize,
    Tint,
    Knob(&'static str, &'static str),
    Prefixes,
    Engines,
    Section,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Entry {
    pub section: Section,
    pub target: Target,
    pub title: String,
    pub hint: &'static str,
    key: String,
    synonyms: &'static str,
}

pub(crate) const ENGINES_TITLE: &str = "Search engines";
pub(crate) const ENGINES_HINT: &str =
    "Type a keyword, a space and a query to search with that engine.";

static INDEX: LazyLock<Vec<Entry>> = LazyLock::new(|| {
    let mut entries = Vec::new();
    for section in Section::ALL {
        entries.extend(section.keys().iter().map(|&key| Entry {
            section,
            target: Target::Key(key),
            title: settings::key_label(key).into(),
            hint: settings::key_hint(key),
            key: key.name().into(),
            synonyms: match key {
                Key::WatchFps => "cursor fps framerate refresh",
                Key::DriveFps => "fps framerate refresh",
                Key::FreezeAfter | Key::UnloadIdleAfter => "suspend inactivity",
                Key::SearchEngine => "provider web query",
                Key::AutoAllowJoin => "permission approval",
                Key::ScanPorts => "localhost discovery",
                Key::MaxSessions | Key::MaxMemory => "sessions limit cap ram",
                _ => section.label(),
            },
        }));
        let (target, title, hint, key, synonyms) = match section {
            Section::Search => (
                Target::Prefixes,
                address_prefix::LIST_TITLE,
                address_prefix::LIST_HINT,
                "address.prefixes",
                "chrome ch chromium webkit wk settings set aliases shortcuts",
            ),
            Section::Agents => (
                Target::AgentApps,
                settings::AGENT_APPS_LABEL,
                settings::AGENT_APPS_HINT,
                "agent-apps",
                "coding mcp skill register",
            ),
            Section::Service => (
                Target::Login,
                settings::LOGIN_LABEL,
                settings::LOGIN_HINT,
                "start-at-login",
                "launch startup autostart off service only menu bar open window",
            ),
            Section::Appearance => (
                Target::InterfaceSize,
                settings::SIZE_LABEL,
                settings::SIZE_HINT,
                "interface-size",
                "appearance ui scale zoom larger smaller bigger text font",
            ),
            Section::AgentCursor => (
                Target::Tint,
                settings::TINT_LABEL,
                settings::TINT_HINT,
                "colour.tint",
                "agent cursor color",
            ),
            Section::Profile | Section::Passwords | Section::Import | Section::Updates => (
                Target::Section,
                section.label(),
                section.description(),
                section.label(),
                match section {
                    Section::Profile => "account storage",
                    Section::Passwords => "credentials logins",
                    Section::Import => "transfer migrate",
                    Section::Updates => "upgrade version release",
                    _ => unreachable!(),
                },
            ),
            _ => continue,
        };
        entries.push(Entry {
            section,
            target,
            title: title.into(),
            hint,
            key: key.into(),
            synonyms,
        });
    }
    entries.push(Entry {
        section: Section::Search,
        target: Target::Engines,
        title: ENGINES_TITLE.into(),
        hint: ENGINES_HINT,
        key: "search.engines".into(),
        synonyms: "custom add keyword shortcut opensearch searxng site",
    });
    entries.extend(CursorSettings::knobs().map(|knob| Entry {
        section: Section::AgentCursor,
        target: Target::Knob(knob.group, knob.name),
        title: settings::knob_label(knob),
        hint: knob.doc.trim(),
        key: format!("{}.{}", knob.group, knob.name),
        synonyms: "agent cursor",
    }));
    entries
});

/// Shorter words start so many titles that they say nothing about intent.
const MIN_TITLE_WORD: usize = 3;

pub struct Match {
    pub entry: &'static Entry,
    /// A word of the title was typed, and enough of it to mean it.
    pub title_hit: bool,
}

fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
}

pub fn find(text: &str) -> Vec<Match> {
    let text = text.to_lowercase();
    let query: Vec<_> = words(&text).collect();
    if query.is_empty() {
        return Vec::new();
    }
    let mut matches: Vec<_> = INDEX
        .iter()
        .filter_map(|entry| {
            let fields =
                [&entry.title, entry.synonyms, &entry.key, entry.hint].map(str::to_lowercase);
            let mut score = [0; 4];
            let mut title_hit = false;
            for word in &query {
                let rank = fields
                    .iter()
                    .position(|field| words(field).any(|part| part.starts_with(word)))?;
                score[rank] += 1;
                title_hit |= rank == 0 && word.chars().count() >= MIN_TITLE_WORD;
            }
            Some((title_hit, score, entry))
        })
        .collect();
    matches.sort_by_key(|(title_hit, score, _)| std::cmp::Reverse((*title_hit, *score)));
    matches
        .into_iter()
        .map(|(title_hit, _, entry)| Match { entry, title_hit })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_settings_row_can_be_found_by_its_full_title() {
        let keys = Section::ALL.iter().map(|s| s.keys().len()).sum::<usize>();
        assert_eq!(INDEX.len(), keys + CursorSettings::knobs().count() + 10);
        for entry in INDEX.iter() {
            let results = find(&entry.title);
            assert!(
                results
                    .iter()
                    .any(|hit| hit.entry == entry && hit.title_hit),
                "{}",
                entry.title
            );
        }
    }

    #[test]
    fn matches_whole_word_starts_and_ranks_title_before_other_fields() {
        assert_eq!(find("FRAMES")[0].entry.target, Target::Key(Key::WatchFps));
        assert_eq!(
            find("cursor fps")[0].entry.target,
            Target::Key(Key::WatchFps)
        );
        for choice in crate::login::AtLogin::ALL {
            assert!(
                find(choice.label())
                    .iter()
                    .any(|hit| hit.entry.target == Target::Login)
            );
        }
        assert!(find("weather berlin").is_empty());
        assert!(find("news").is_empty());
        assert!(!find("fr").is_empty());
        assert!(find("fr").iter().all(|hit| !hit.title_hit));
        assert!(find("fra")[0].title_hit);
    }
}
