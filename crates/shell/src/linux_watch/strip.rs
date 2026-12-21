//! The session's open tabs, shown in a strip above the address bar so the
//! person can choose which one the window watches.

use std::time::Duration;

use gpui::Keystroke;

use crate::watched_input::dialogs::visible_char;

/// How often the window reads the tab list.
const POLL: Duration = Duration::from_secs(1);
/// The longest wait between reads while the service does not answer.
const MAX_POLL: Duration = Duration::from_secs(8);

/// Longer labels end in an ellipsis.
const MAX_LABEL: usize = 28;

const CLOSED: &str = "This tab was closed. Choose another tab above.";

#[derive(Clone, Debug, PartialEq)]
pub(super) struct StripTab {
    pub id: String,
    pub label: String,
}

impl StripTab {
    /// Names the button by its tab, not its place in the list, so a press
    /// stays with the tab it began on when the list changes under it.
    pub fn element_id(&self) -> String {
        format!("tab:{}", self.id)
    }

    pub fn new(id: &str, title: &str, url: &str) -> Self {
        let id = canonical(id);
        Self {
            label: label(&id, title, url),
            id,
        }
    }
}

/// The id the tab list uses: the service also accepts `t1@0` for `t1`.
pub(super) fn canonical(tab: &str) -> String {
    match tab.rsplit_once('@') {
        Some((id, epoch)) => match epoch.parse::<u32>() {
            Ok(0) => id.to_owned(),
            Ok(n) => format!("{id}@{n}"),
            Err(_) => tab.to_owned(),
        },
        None => tab.to_owned(),
    }
}

/// Text of a page or an agent on one line: control and direction-changing
/// characters become white space, runs of white space become one space.
pub(super) fn clean(text: &str) -> String {
    let text: String = text.chars().map(visible_char).collect();
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `text`, ending in an ellipsis when it is longer than `max` characters.
pub(super) fn cut(text: &str, max: usize) -> String {
    if text.chars().count() > max {
        let head: String = text.chars().take(max - 1).collect();
        format!("{}…", head.trim_end())
    } else {
        text.to_owned()
    }
}

/// The page's title, else its address, else the tab's id.
fn label(id: &str, title: &str, url: &str) -> String {
    let text = [clean(title), clean(url)]
        .into_iter()
        .find(|text| !text.is_empty())
        .unwrap_or_else(|| format!("Tab {id}"));
    cut(&text, MAX_LABEL)
}

/// Whether a tab list the service gave leaves out the watched tab.
pub(super) fn is_gone(tabs: &[StripTab], watched: &str) -> bool {
    let watched = canonical(watched);
    !tabs.iter().any(|tab| tab.id == watched)
}

/// What an ended watch says: to choose another tab when the watched one is
/// gone and there is another, else `message`, the watch's own reason.
pub(super) fn ended_notice<'a>(tabs: &[StripTab], watched: &str, message: &'a str) -> &'a str {
    if !tabs.is_empty() && is_gone(tabs, watched) {
        CLOSED
    } else {
        message
    }
}

/// How long to wait before the next read, after one that waited `last`.
pub(super) fn next_poll(last: Duration, answered: bool) -> Duration {
    if answered {
        POLL
    } else {
        (last * 2).clamp(POLL, MAX_POLL)
    }
}

/// The keys that switch tabs in a browser on Linux: `Some(true)` for the next
/// tab, `Some(false)` for the one before. The page never gets them.
pub(super) fn shortcut(stroke: &Keystroke) -> Option<bool> {
    let modifiers = stroke.modifiers;
    if !modifiers.control || modifiers.alt || modifiers.platform {
        return None;
    }
    match (stroke.key.as_str(), modifiers.shift) {
        ("tab", shift) => Some(!shift),
        ("pagedown", false) => Some(true),
        ("pageup", false) => Some(false),
        _ => None,
    }
}

/// The tab after or before the watched one, around the ends. From a watched
/// tab that is gone, the first or the last.
pub(super) fn neighbor<'a>(
    tabs: &'a [StripTab],
    watched: &str,
    forward: bool,
) -> Option<&'a StripTab> {
    let last = tabs.len().checked_sub(1)?;
    let at = tabs.iter().position(|tab| tab.id == watched);
    let next = match (at, forward) {
        (Some(at), true) if at < last => at + 1,
        (_, true) => 0,
        (Some(at), false) if at > 0 => at - 1,
        (_, false) => last,
    };
    tabs.get(next)
}

#[derive(Debug, PartialEq)]
pub(super) enum Switch {
    /// Watch this tab.
    To,
    /// Already watching it.
    Stay,
    /// The person holds control of the watched tab and hands it back first.
    HandBackFirst,
    /// A control change or an answer is on its way.
    Wait,
}

/// What choosing `target` in the strip does. Switching only changes what the
/// person watches, so it never takes control or hands it back by itself. A
/// watch that ended holds nothing and can go anywhere.
pub(super) fn switch(
    watched: &str,
    target: &str,
    driving: bool,
    pending: bool,
    ended: bool,
) -> Switch {
    if ended {
        Switch::To
    } else if watched == target {
        Switch::Stay
    } else if pending {
        Switch::Wait
    } else if driving {
        Switch::HandBackFirst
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
        assert_eq!(label("t1", "a\n\tb\u{0}  c\u{202e}d", ""), "a b c d");
        assert_eq!(
            label("t1", "\u{200f}\u{202e}", "https://a.test/"),
            "https://a.test/"
        );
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
    fn an_ended_watch_offers_another_tab_only_when_there_is_one() {
        let tabs = vec![StripTab::new("a", "One", "")];
        assert_eq!(ended_notice(&tabs, "b", "Why."), CLOSED);
        assert_eq!(ended_notice(&tabs, "a", "Why."), "Why.");
        assert_eq!(ended_notice(&[], "a", "Why."), "Why.");
    }

    #[test]
    fn an_alias_names_the_same_tab_as_its_id() {
        assert_eq!(canonical("t1@0"), "t1");
        assert_eq!(canonical("t1@01"), "t1@1");
        assert_eq!(canonical("t1@x"), "t1@x");
        let tabs = vec![StripTab::new("t1@0", "One", "")];
        assert_eq!(tabs[0].id, "t1");
        assert!(!is_gone(&tabs, "t1@0"));
        assert!(!is_gone(&tabs, "t1"));
    }

    #[test]
    fn a_button_keeps_its_identity_when_the_list_changes() {
        let list = |ids: &[&str]| -> Vec<StripTab> {
            ids.iter().map(|id| StripTab::new(id, id, "")).collect()
        };
        let before = list(&["a", "b", "c"]);
        let after = list(&["b", "c"]);
        assert_eq!(before[1].element_id(), after[0].element_id());
        assert_ne!(before[1].element_id(), after[1].element_id());
        assert_ne!(before[0].element_id(), before[1].element_id());
    }

    #[test]
    fn switching_waits_for_a_hand_back_and_never_changes_control() {
        assert_eq!(switch("a", "b", false, false, false), Switch::To);
        assert_eq!(switch("a", "a", false, false, false), Switch::Stay);
        assert_eq!(switch("a", "a", true, false, false), Switch::Stay);
        assert_eq!(switch("a", "b", true, false, false), Switch::HandBackFirst);
        assert_eq!(switch("a", "b", false, true, false), Switch::Wait);
        assert_eq!(switch("a", "b", true, true, false), Switch::Wait);
    }

    #[test]
    fn a_browsers_tab_keys_switch_and_others_stay_with_the_page() {
        let stroke = |keys: &'static str| Keystroke::parse(keys).unwrap();
        assert_eq!(shortcut(&stroke("ctrl-tab")), Some(true));
        assert_eq!(shortcut(&stroke("ctrl-shift-tab")), Some(false));
        assert_eq!(shortcut(&stroke("ctrl-pagedown")), Some(true));
        assert_eq!(shortcut(&stroke("ctrl-pageup")), Some(false));
        for page in ["tab", "shift-tab", "pagedown", "ctrl-alt-tab", "ctrl-a"] {
            assert_eq!(shortcut(&stroke(page)), None, "{page}");
        }
    }

    #[test]
    fn tab_keys_go_around_the_strip_and_leave_a_closed_tab() {
        let tabs: Vec<_> = ["a", "b", "c"].map(|id| StripTab::new(id, id, "")).into();
        let next = |watched, forward| neighbor(&tabs, watched, forward).unwrap().id.as_str();
        assert_eq!((next("a", true), next("c", true)), ("b", "a"));
        assert_eq!((next("b", false), next("a", false)), ("a", "c"));
        assert_eq!((next("gone", true), next("gone", false)), ("a", "c"));
        assert_eq!(neighbor(&tabs[..1], "a", true), Some(&tabs[0]));
        assert_eq!(neighbor(&[], "a", true), None);
    }

    #[test]
    fn reads_slow_down_while_the_service_is_away_and_recover_at_once() {
        let waits = std::iter::successors(Some(POLL), |last| Some(next_poll(*last, false)));
        let seconds: Vec<_> = waits.take(6).map(|wait| wait.as_secs()).collect();
        assert_eq!(seconds, [1, 2, 4, 8, 8, 8]);
        assert_eq!(next_poll(MAX_POLL, true), POLL);
    }

    #[test]
    fn an_ended_watch_can_pick_any_tab_even_with_stale_control() {
        assert_eq!(switch("a", "b", true, true, true), Switch::To);
        assert_eq!(switch("a", "a", true, false, true), Switch::To);
    }
}
