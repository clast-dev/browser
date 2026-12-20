//! The session's open tabs, shown in a strip above the address bar so the
//! person can choose which one the window watches.

/// Longer labels end in an ellipsis.
const MAX_LABEL: usize = 28;

pub(super) const CLOSED: &str = "This tab was closed. Choose another tab above.";

#[derive(Clone, Debug, PartialEq)]
pub(super) struct StripTab {
    pub id: String,
    pub label: String,
}

impl StripTab {
    pub fn new(id: &str, title: &str, url: &str) -> Self {
        Self {
            id: id.to_owned(),
            label: label(id, title, url),
        }
    }
}

/// The page's title, else its address, else the tab's id. The title is page
/// text: control and direction-changing characters go, runs of white space
/// become one space.
fn label(id: &str, title: &str, url: &str) -> String {
    let clean = |text: &str| {
        let text: String = text
            .chars()
            .filter(|c| {
                !(c.is_control() && !c.is_whitespace()
                    || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
            })
            .collect();
        text.split_whitespace().collect::<Vec<_>>().join(" ")
    };
    let text = [clean(title), clean(url)]
        .into_iter()
        .find(|text| !text.is_empty())
        .unwrap_or_else(|| format!("Tab {id}"));
    if text.chars().count() > MAX_LABEL {
        let head: String = text.chars().take(MAX_LABEL - 1).collect();
        format!("{}…", head.trim_end())
    } else {
        text
    }
}

/// Whether a tab list the service gave leaves out the watched tab.
pub(super) fn is_gone(tabs: &[StripTab], watched: &str) -> bool {
    !tabs.iter().any(|tab| tab.id == watched)
}

#[derive(Debug, PartialEq)]
pub(super) enum Switch {
    /// Watch this tab.
    To,
    /// Already watching it.
    Stay,
    Refused(&'static str),
}

/// What choosing `target` in the strip does. Switching only changes what the
/// person watches, so it never takes control or hands it back: while the
/// person holds control of the watched tab, they hand it back first. A watch
/// that ended holds nothing and can go anywhere.
pub(super) fn switch(
    watched: &str,
    target: &str,
    driving: bool,
    pending: bool,
    ended: bool,
) -> Switch {
    if !ended && driving {
        Switch::Refused("Hand back control before watching another tab.")
    } else if !ended && pending {
        Switch::Refused("Wait for the control change to finish.")
    } else if !ended && watched == target {
        Switch::Stay
    } else {
        Switch::To
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_prefer_the_title_then_the_address_then_the_id() {
        assert_eq!(label("t1", "Inbox", "https://a.test/"), "Inbox");
        assert_eq!(label("t1", "  ", "https://a.test/x"), "https://a.test/x");
        assert_eq!(label("t7", "", ""), "Tab t7");
    }

    #[test]
    fn labels_cut_long_text_and_drop_what_a_page_could_abuse() {
        let long = label("t1", &"w".repeat(100), "");
        assert_eq!(long.chars().count(), MAX_LABEL);
        assert!(long.ends_with('…'));
        assert_eq!(label("t1", "a\n\tb\u{0}  c\u{202e}d", ""), "a b cd");
        assert_eq!(
            label("t1", &"é".repeat(MAX_LABEL), ""),
            "é".repeat(MAX_LABEL)
        );
    }

    #[test]
    fn a_tab_list_keeps_its_order_and_compares_by_value() {
        let before = vec![StripTab::new("a", "One", ""), StripTab::new("b", "Two", "")];
        let same = vec![StripTab::new("a", "One", ""), StripTab::new("b", "Two", "")];
        let retitled = vec![StripTab::new("a", "One", ""), StripTab::new("b", "2", "")];
        let reordered = vec![before[1].clone(), before[0].clone()];
        assert_eq!(before, same);
        assert_ne!(before, retitled);
        assert_ne!(before, reordered);
    }

    #[test]
    fn the_watched_tab_is_gone_when_the_list_leaves_it_out() {
        let tabs = vec![StripTab::new("a", "One", "")];
        assert!(!is_gone(&tabs, "a"));
        assert!(is_gone(&tabs, "b"));
        assert!(is_gone(&[], "a"));
    }

    #[test]
    fn switching_waits_for_a_hand_back_and_never_changes_control() {
        assert_eq!(switch("a", "b", false, false, false), Switch::To);
        assert_eq!(switch("a", "a", false, false, false), Switch::Stay);
        assert!(matches!(
            switch("a", "b", true, false, false),
            Switch::Refused(_)
        ));
        assert!(matches!(
            switch("a", "b", false, true, false),
            Switch::Refused(_)
        ));
    }

    #[test]
    fn an_ended_watch_can_pick_any_tab_even_with_stale_control() {
        assert_eq!(switch("a", "b", true, true, true), Switch::To);
        assert_eq!(switch("a", "a", true, false, true), Switch::To);
    }
}
