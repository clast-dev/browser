//! Element anchors that hide a part of their page text. The text is what
//! finds the element, so the workspace keeps it, and the anchor names it.

use std::collections::VecDeque;
use std::sync::Mutex;

use serde_json::{Value, json};

use crate::secrets::Redactor;
use crate::{lock, random_hex};

/// Anchors with hidden text kept for a workspace. A person picks each.
const MAX_KEPT: usize = 256;

/// The key in a hidden anchor's JSON that names its [`Kept`] text.
const KEPT: &str = "kept";

/// Oldest pick first: the id, and the anchor as the engine wrote it.
#[derive(Default)]
pub(crate) struct Kept(Mutex<VecDeque<(String, String)>>);

impl Kept {
    /// `dom` without the values of `known`, for [`Self::whole`] to find again.
    pub(crate) fn hide(&self, known: &Redactor, dom: String) -> String {
        // An app's host can answer anything: what does not parse shows nothing.
        let page: Value = clast_browser_engine::from_page_json(&dom).unwrap_or_default();
        let mut shown = page.clone();
        hide_strings(known, &mut shown);
        if shown == page && page.is_object() {
            return dom;
        }
        let id = self.keep(dom);
        match shown.as_object_mut() {
            Some(anchor) => {
                anchor.insert(KEPT.into(), id.into());
                shown.to_string()
            }
            None => json!({ KEPT: id }).to_string(),
        }
    }

    /// The anchor as the engine wrote it. `None` for a hidden one that is no
    /// longer kept.
    pub(crate) fn whole(&self, dom: &str) -> Option<String> {
        let id = serde_json::from_str::<Value>(dom)
            .ok()
            .and_then(|anchor| Some(anchor.get(KEPT)?.as_str()?.to_owned()));
        let Some(id) = id else {
            return Some(dom.to_owned());
        };
        let kept = lock(&self.0);
        let (_, dom) = kept.iter().find(|(known, _)| *known == id)?;
        Some(dom.clone())
    }

    fn keep(&self, dom: String) -> String {
        let mut kept = lock(&self.0);
        if let Some(at) = kept.iter().position(|(_, known)| *known == dom) {
            let again = kept.remove(at).expect("just found");
            let id = again.0.clone();
            kept.push_back(again);
            return id;
        }
        if kept.len() == MAX_KEPT {
            kept.pop_front();
        }
        let id = random_hex();
        kept.push_back((id.clone(), dom));
        id
    }
}

/// Not keys and numbers, which are the engine's own words: a password `text`
/// or `1` would hide a part of every anchor.
fn hide_strings(known: &Redactor, value: &mut Value) {
    match value {
        Value::String(text) => known.str(text),
        Value::Array(values) => values.iter_mut().for_each(|v| hide_strings(known, v)),
        Value::Object(object) => object.values_mut().for_each(|v| hide_strings(known, v)),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ANCHOR: &str = r#"{"root":null,"path":[["div",1]],"tag":"div","text":"Key Hunter22","context":{"kind":"region","text":"For Hunter22"},"lookalikes":1,"strict":{"identity":["Hunter22","","","","",""],"scope":["id","at-Hunter22",""],"count":1}}"#;

    fn known(passwords: &[&str]) -> std::sync::Arc<Redactor> {
        let passwords: Vec<_> = passwords.iter().map(|p| (*p).to_owned()).collect();
        Redactor::passwords(&passwords).unwrap()
    }

    #[test]
    fn a_hidden_anchor_shows_no_password_and_still_names_the_whole_one() {
        let kept = Kept::default();
        let shown = kept.hide(&known(&["Hunter22"]), ANCHOR.into());
        assert!(!shown.contains("Hunter22"), "{shown}");
        assert_eq!(shown.matches("[secret]").count(), 4, "{shown}");
        assert_eq!(kept.whole(&shown).as_deref(), Some(ANCHOR));
        // The same element picked again takes no more room.
        assert_eq!(kept.hide(&known(&["Hunter22"]), ANCHOR.into()), shown);
        assert_eq!(Kept::default().whole(&shown), None);
    }

    #[test]
    fn the_start_of_a_password_that_the_engine_cut_off_does_not_show() {
        let kept = Kept::default();
        let cut = ANCHOR.replace("Key Hunter22", "Key Hunter");
        let shown = kept.hide(&known(&["Hunter22"]), cut.clone());
        assert!(!shown.contains("Hunter"), "{shown}");
        assert_eq!(kept.whole(&shown), Some(cut));
    }

    #[test]
    fn an_anchor_with_nothing_to_hide_stays_as_it_is() {
        let kept = Kept::default();
        for password in ["Other333", "lookalikes", "1"] {
            let shown = kept.hide(&known(&[password]), ANCHOR.into());
            assert_eq!(shown, ANCHOR, "{password}");
        }
        assert_eq!(kept.whole(ANCHOR).as_deref(), Some(ANCHOR));
    }

    #[test]
    fn an_answer_that_is_no_anchor_shows_nothing() {
        let kept = Kept::default();
        for answer in ["Hunter22 {", "\"Hunter22\"", "[\"Hunter22\"]"] {
            let shown = kept.hide(&known(&["Other333"]), answer.into());
            assert!(!shown.contains("Hunter22"), "{shown}");
            assert_eq!(kept.whole(&shown).as_deref(), Some(answer));
        }
    }

    #[test]
    fn only_the_latest_picks_are_kept() {
        let kept = Kept::default();
        let pick = |n: usize| {
            let anchor = ANCHOR.replace("Key", &format!("Key {n}"));
            kept.hide(&known(&["Hunter22"]), anchor)
        };
        let first = pick(0);
        let second = pick(1);
        (2..=MAX_KEPT).for_each(|n| drop(pick(n)));
        assert_eq!(kept.whole(&first), None);
        assert!(kept.whole(&second).is_some());
    }
}
