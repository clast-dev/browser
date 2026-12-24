//! What the History view shows, from the service's [`HistoryEntry`] list:
//! the clear ranges, the search text and each entry's row. The GPUI code
//! only draws these values.

use clast_browser_sdk::{Endpoint, HistoryEntry};

use crate::sessions;

/// The most entries the view asks the service for.
pub const LIMIT: usize = 500;

/// What to change before the list is read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    None,
    /// Remove the entry with this id.
    Delete(String),
    /// Remove the visits at or after the time, or all of them.
    Clear(Option<u64>),
}

/// Makes `change` with the owner token, then reads the history for `text`.
pub async fn change(
    endpoint: &Endpoint,
    change: Change,
    text: Option<&str>,
) -> clast_browser_sdk::Result<Vec<HistoryEntry>> {
    let mut owner = endpoint.for_person().await?;
    match change {
        Change::None => {}
        Change::Delete(id) => owner.browser().history_delete(&[id]).await?,
        Change::Clear(since) => owner.browser().history_clear(since).await?,
    }
    owner.browser().history(text, Some(LIMIT)).await
}

/// What Clear history removes: the visits of the last hour, day or week,
/// or all of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Range {
    Hour,
    Day,
    Week,
    All,
}

impl Range {
    pub const ALL: [Self; 4] = [Self::Hour, Self::Day, Self::Week, Self::All];

    pub fn label(self) -> &'static str {
        match self {
            Self::Hour => "Last hour",
            Self::Day => "Last day",
            Self::Week => "Last week",
            Self::All => "Everything",
        }
    }

    /// The `since` the service clears from (Unix milliseconds), given the
    /// time now; `None` clears everything.
    pub fn since(self, now_ms: u64) -> Option<u64> {
        let back = match self {
            Self::Hour => 3_600_000,
            Self::Day => 86_400_000,
            Self::Week => 7 * 86_400_000,
            Self::All => return None,
        };
        Some(now_ms.saturating_sub(back))
    }
}

/// The text the service searches title and address for; `None` for blank
/// text, which lists everything.
pub fn query(text: &str) -> Option<String> {
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub id: String,
    /// The page's title, or its address when it has none.
    pub title: String,
    pub url: String,
    /// "3m ago".
    pub when: String,
    /// "Agent w3" for a visit an agent made, `None` for the person's own.
    pub agent: Option<String>,
}

impl Row {
    pub fn of(entry: &HistoryEntry, now_ms: u64) -> Self {
        let title = if entry.title.is_empty() {
            entry.url.clone()
        } else {
            entry.title.clone()
        };
        Self {
            id: entry.id.clone(),
            title,
            url: entry.url.clone(),
            when: format!(
                "{} ago",
                sessions::duration(now_ms.saturating_sub(entry.at))
            ),
            agent: match &entry.app_grant {
                Some(grant) => Some(format!("App {grant}")),
                None => entry.agent.as_ref().map(|agent| format!("Agent {agent}")),
            },
        }
    }
}

pub fn rows(entries: &[HistoryEntry], now_ms: u64) -> Vec<Row> {
    entries.iter().map(|entry| Row::of(entry, now_ms)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 10 * 86_400_000;

    fn entry(title: &str, agent: Option<&str>, ago: u64) -> HistoryEntry {
        serde_json::from_value(serde_json::json!({
            "id": "h1", "url": "http://a.test/", "title": title, "at": NOW - ago,
            "agent": agent,
        }))
        .unwrap()
    }

    #[test]
    fn ranges_clear_from_a_point_back_in_time_and_everything_from_none() {
        assert_eq!(Range::Hour.since(NOW), Some(NOW - 3_600_000));
        assert_eq!(Range::Day.since(NOW), Some(NOW - 86_400_000));
        assert_eq!(Range::Week.since(NOW), Some(NOW - 7 * 86_400_000));
        assert_eq!(Range::All.since(NOW), None);
        assert_eq!(Range::Week.since(1000), Some(0));
    }

    #[test]
    fn blank_search_text_lists_everything() {
        assert_eq!(query("  "), None);
        assert_eq!(query(" Docs "), Some("Docs".to_owned()));
    }

    #[test]
    fn rows_show_the_age_and_mark_an_agents_visit() {
        let person = Row::of(&entry("Docs", None, 125_000), NOW);
        assert_eq!(person.title, "Docs");
        assert_eq!(person.when, "2m ago");
        assert_eq!(person.agent, None);
        let agent = Row::of(&entry("", Some("w3"), 0), NOW);
        assert_eq!(agent.title, "http://a.test/");
        assert_eq!(agent.agent.as_deref(), Some("Agent w3"));
    }
}
