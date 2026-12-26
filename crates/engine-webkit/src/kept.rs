//! Element anchors that hide a password in their page text. The text is what
//! finds the element, so it stays in this process, and the anchor names it.
//! On Chromium the service does this, which knows the passwords there.

use std::cell::RefCell;
use std::collections::VecDeque;

use objc2_foundation::NSUUID;
use serde_json::{Value, json};

use crate::passwords::hide;

/// Anchors with hidden text kept in the app. A person picks each.
const MAX_KEPT: usize = 256;

/// The key in a hidden anchor's JSON that names its [`Kept`] text. Not the
/// service's, which looks for its own first.
const KEPT: &str = "clast.app_kept";

struct Kept {
    id: String,
    page: String,
    /// The anchor as the page's script wrote it.
    dom: String,
}

thread_local! {
    /// Oldest pick first. All of it runs on the AppKit thread.
    static ANCHORS: RefCell<VecDeque<Kept>> = const { RefCell::new(VecDeque::new()) };
}

/// `dom`, picked on the page at `url`, without `passwords`, for [`whole`] to
/// find again.
pub(super) fn anchor(passwords: &[String], url: &str, dom: String) -> String {
    if passwords.is_empty() {
        return dom;
    }
    // What does not parse shows nothing.
    let anchor: Value = clast_browser_engine::from_page_json(&dom).unwrap_or_default();
    let mut shown = anchor.clone();
    hide_strings(passwords, &mut shown);
    if shown == anchor && anchor.is_object() {
        return dom;
    }
    let id = NSUUID::UUID().UUIDString().to_string();
    match shown.as_object_mut() {
        Some(anchor) => anchor.insert(KEPT.into(), id.clone().into()),
        None => {
            shown = json!({ KEPT: id });
            None
        }
    };
    ANCHORS.with_borrow_mut(|kept| {
        if kept.len() == MAX_KEPT {
            kept.pop_front();
        }
        kept.push_back(Kept {
            id,
            page: page(url).to_owned(),
            dom,
        });
    });
    shown.to_string()
}

/// The anchor as the page's script wrote it, to look up in the page at `url`.
/// `None` for a hidden one that is no longer kept, or is of another page: an
/// agent could try its guesses there. Without a `url` for the app's own
/// lookups, whose anchors no agent chooses.
pub(super) fn whole(dom: &str, url: Option<&str>) -> Option<String> {
    let id = serde_json::from_str::<Value>(dom)
        .ok()
        .and_then(|anchor| Some(anchor.get(KEPT)?.as_str()?.to_owned()));
    let Some(id) = id else {
        return Some(dom.to_owned());
    };
    ANCHORS.with_borrow(|kept| {
        let whole = kept.iter().find(|k| k.id == id)?;
        url.is_none_or(|url| page(url) == whole.page)
            .then(|| whole.dom.clone())
    })
}

fn page(url: &str) -> &str {
    url.split_once('#').map_or(url, |(page, _)| page)
}

/// Not keys and numbers, which are the script's own words.
fn hide_strings(passwords: &[String], value: &mut Value) {
    match value {
        Value::String(text) => *text = hide(text, passwords),
        Value::Array(values) => values.iter_mut().for_each(|v| hide_strings(passwords, v)),
        Value::Object(object) => object.values_mut().for_each(|v| hide_strings(passwords, v)),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE: &str = "https://a.test/login";
    const ANCHOR: &str = r#"{"path":[["div",1]],"tag":"div","text":"Key Hunter22","context":{"kind":"region","text":"For Hunt"},"lookalikes":1}"#;

    #[test]
    fn a_hidden_anchor_shows_no_password_and_still_names_the_whole_one() {
        let shown = anchor(&["Hunter22".into()], PAGE, ANCHOR.into());
        assert!(!shown.contains("Hunt"), "{shown}");
        assert_eq!(
            whole(&shown, Some("https://a.test/login#top")).as_deref(),
            Some(ANCHOR)
        );
        assert_eq!(whole(&shown, Some("https://b.test/login")), None);
        assert_eq!(whole(&shown, None).as_deref(), Some(ANCHOR));
        let forged = shown.replace(KEPT, "clast.kept");
        assert_eq!(whole(&forged, None).as_deref(), Some(&*forged));
        for _ in 0..MAX_KEPT {
            anchor(&["Hunter22".into()], PAGE, ANCHOR.into());
        }
        assert_eq!(whole(&shown, None), None, "only the latest picks are kept");
    }

    #[test]
    fn an_anchor_with_nothing_to_hide_stays_as_it_is() {
        for passwords in [vec![], vec!["Other333".to_owned()], vec!["1".to_owned()]] {
            assert_eq!(anchor(&passwords, PAGE, ANCHOR.into()), ANCHOR);
        }
        assert_eq!(whole(ANCHOR, Some(PAGE)).as_deref(), Some(ANCHOR));
        let shown = anchor(&["Other333".into()], PAGE, "Hunter22 {".into());
        assert!(!shown.contains("Hunter22"), "{shown}");
    }
}
