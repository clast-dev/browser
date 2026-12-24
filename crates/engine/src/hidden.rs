//! How an engine hides password values in the text of a snapshot. The service
//! uses it to know what is left of a workflow's secret that holds one.

use std::cell::Cell;
use std::collections::{BTreeMap, HashSet};

/// The shortest earlier password that is hidden inside a longer text. Shorter,
/// it would take letters off ordinary text for as long as the tab is open: the
/// rule of the service's replies about traffic.
pub const MIN_COPIED: usize = 4;

/// How many bytes one snapshot may search for its passwords, each value
/// counted: a page chooses both, and could hold a thread for seconds. It takes
/// a few hundred values on a page of hundreds of kilobytes to get there.
const MAX_SEARCHED: usize = 64 << 20;

/// Password values to hide in page text.
#[derive(Default)]
pub struct Hidden {
    anywhere: HashSet<String>,
    /// Hidden only where one is all of a text.
    whole: HashSet<String>,
    searched: Cell<usize>,
}

impl Hidden {
    pub fn is_empty(&self) -> bool {
        self.anywhere.is_empty() && self.whole.is_empty()
    }

    /// Hides `value` inside a longer text if it has `min` characters.
    pub fn add(&mut self, value: &str, min: usize) {
        // Accessible names collapse whitespace in embedded values.
        let normalized = value.split_ascii_whitespace().collect::<Vec<_>>().join(" ");
        for form in [value.to_owned(), normalized] {
            if form.chars().nth(min - 1).is_some() {
                self.anywhere.insert(form);
            } else if !form.is_empty() {
                self.whole.insert(form);
            }
        }
    }

    /// The values as the host of an address has them.
    pub fn lowercase(&self) -> Self {
        let lower = |all: &HashSet<String>| all.iter().map(|v| v.to_ascii_lowercase()).collect();
        Self {
            anywhere: lower(&self.anywhere),
            whole: lower(&self.whole),
            searched: self.searched.clone(),
        }
    }

    /// `None` for a text that holds none of the values. Past
    /// [`MAX_SEARCHED`], no text shows.
    pub fn redact(&self, text: &str) -> Option<String> {
        if self.whole.contains(text.trim()) {
            return Some("[secret]".into());
        }
        // Where a value starts in the text, and where the longest there ends.
        let mut matches = BTreeMap::new();
        // A searcher costs the value's length to set up.
        for value in self.anywhere.iter().filter(|v| v.len() <= text.len()) {
            let searched = self.searched.get() + text.len();
            // Once spent, it stays so: a shorter text does not show either.
            self.searched.set(searched.min(MAX_SEARCHED));
            if searched > MAX_SEARCHED {
                return Some("[secret]".into());
            }
            for (start, value) in text.match_indices(value.as_str()) {
                let end = matches.entry(start).or_insert(0);
                *end = (*end).max(start + value.len());
            }
        }
        if matches.is_empty() {
            return None;
        }
        // A mark that is there stays as it is, also for the password `secret`.
        for (start, mark) in text.match_indices("[secret]") {
            let end = matches.entry(start).or_insert(0);
            *end = (*end).max(start + mark.len());
        }
        let mut out = String::new();
        let mut end = 0;
        for (start, stop) in matches {
            if start >= end {
                out.push_str(&text[end..start]);
                out.push_str("[secret]");
            }
            end = end.max(stop);
        }
        out.push_str(&text[end..]);
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A page chooses both the values and the text.
    #[test]
    fn a_text_of_repeated_passwords_is_searched_for_a_bounded_time() {
        let mut hidden = Hidden::default();
        for n in 4..260 {
            hidden.add(&"a".repeat(n), MIN_COPIED);
        }
        for text in ["a".repeat(1 << 20), "b".repeat(1 << 10)] {
            assert_eq!(hidden.redact(&text).as_deref(), Some("[secret]"));
        }
        assert_eq!(hidden.searched.get(), MAX_SEARCHED);
    }
}
