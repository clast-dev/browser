//! The snapshots a client may ask for the changes since (#627), and those
//! changes as a unified diff without context lines.

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use clast_browser_protocol::{Compared, SECRET_MARK, SNAPSHOT_START, SnapshotScope, WholeReason};

use crate::{lock, random_hex, scope};

/// A workspace keeps its newest baselines, at most this many and at most
/// this much text.
const MAX_KEPT: usize = 32;
const MAX_BYTES: usize = 8 << 20;

/// Past this the diff may name more lines than it needs to.
const DIFF_TIME: Duration = Duration::from_secs(1);

/// The longest name a hunk's heading repeats; a longer one is left out.
const MAX_HEADING: usize = 80;

/// What a snapshot shows, and to whom. Two texts compare only when all of it
/// but the revision is the same.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Shown {
    /// Who asked ([`crate::Access::client`]).
    pub(crate) client: Option<String>,
    pub(crate) tab: String,
    pub(crate) scope: SnapshotScope,
    pub(crate) revision: u64,
}

struct Baseline {
    id: String,
    of: Shown,
    text: String,
    /// What the tab's password fields had held by then.
    passwords: Vec<String>,
}

/// Oldest use first.
#[derive(Default)]
pub(crate) struct Baselines(Mutex<VecDeque<Baseline>>);

pub(crate) struct Answer {
    /// The changes, or the whole snapshot.
    pub(crate) text: String,
    pub(crate) baseline: Option<String>,
    pub(crate) compared: Option<Compared>,
}

impl Baselines {
    /// Answers a snapshot whose call named the baseline `since`, and keeps it
    /// as the next one. `passwords`: what the tab's password fields held.
    /// Compares large texts, so not on the runtime's threads.
    pub(crate) fn answer(
        &self,
        since: &str,
        of: Shown,
        snapshot: scope::Scoped,
        passwords: Vec<String>,
    ) -> Answer {
        let whole = |text, baseline, reason| Answer {
            text,
            baseline,
            compared: Some(Compared::Whole { reason }),
        };
        let text = snapshot.text;
        // A line that moves past the limit would look removed.
        if snapshot.truncated {
            return whole(text, None, WholeReason::Truncated);
        }
        if text.len() > MAX_BYTES {
            return whole(text, None, WholeReason::TooLarge);
        }
        if since == SNAPSHOT_START {
            return Answer {
                baseline: Some(self.keep(of, &text, passwords)),
                text,
                compared: None,
            };
        }
        let old = match self.find(since, &of, &passwords) {
            Ok(old) => old,
            Err(reason) => {
                let baseline = Some(self.keep(of, &text, passwords));
                return whole(text, baseline, reason);
            }
        };
        if old == text {
            return Answer {
                text: String::new(),
                baseline: Some(since.to_owned()),
                compared: Some(Compared::Changes {
                    removed: 0,
                    added: 0,
                }),
            };
        }
        let baseline = Some(self.keep(of, &text, passwords));
        let Some(diff) = diff(&old, &text, Instant::now() + DIFF_TIME) else {
            return whole(text, baseline, WholeReason::Shorter);
        };
        // Not every engine says what its password fields held. The line that
        // is masked now may be there unmasked in the baseline.
        let mut added = diff.text.lines().filter(|line| line.starts_with('+'));
        if added.any(|line| line.contains(SECRET_MARK)) {
            return whole(text, baseline, WholeReason::Password);
        }
        Answer {
            text: diff.text,
            baseline,
            compared: Some(Compared::Changes {
                removed: diff.removed,
                added: diff.added,
            }),
        }
    }

    pub(crate) fn close(&self, tab: &str) {
        lock(&self.0).retain(|b| b.of.tab != tab);
    }

    pub(crate) fn clear(&self) {
        lock(&self.0).clear();
    }

    /// The text of baseline `id`. One of another tab or client is as unknown
    /// as one that expired.
    fn find(&self, id: &str, of: &Shown, passwords: &[String]) -> Result<String, WholeReason> {
        let mut kept = lock(&self.0);
        let at = kept
            .iter()
            .position(|b| b.id == id && b.of.tab == of.tab && b.of.client == of.client)
            .ok_or(WholeReason::UnknownBaseline)?;
        let known = &kept[at].of;
        if known.revision != of.revision {
            return Err(WholeReason::Navigated);
        }
        if known.scope != of.scope {
            return Err(WholeReason::OtherScope);
        }
        if kept[at].passwords != passwords {
            return Err(WholeReason::Password);
        }
        let baseline = kept.remove(at).expect("just found");
        let text = baseline.text.clone();
        kept.push_back(baseline);
        Ok(text)
    }

    fn keep(&self, of: Shown, text: &str, passwords: Vec<String>) -> String {
        let mut kept = lock(&self.0);
        let id = loop {
            let id = random_hex()[..8].to_owned();
            if kept.iter().all(|b| b.id != id) {
                break id;
            }
        };
        kept.push_back(Baseline {
            id: id.clone(),
            of,
            text: text.to_owned(),
            passwords,
        });
        let mut bytes: usize = kept.iter().map(|b| b.text.len()).sum();
        while kept.len() > MAX_KEPT || bytes > MAX_BYTES {
            let Some(oldest) = kept.pop_front() else {
                break;
            };
            bytes -= oldest.text.len();
        }
        id
    }
}

struct Diff {
    text: String,
    removed: u64,
    added: u64,
}

/// The changes from `old` to `new`, unless the whole of `new` is no longer.
/// Every line of a snapshot is one line of text whose names and values are
/// JSON-quoted, so a page cannot write a line of the diff itself.
fn diff(old: &str, new: &str, deadline: Instant) -> Option<Diff> {
    let whole = new.len();
    let (old, new): (Vec<_>, Vec<_>) = (old.lines().collect(), new.lines().collect());
    let (old_parents, new_parents) = (scope::parents(&old), scope::parents(&new));
    let algorithm = similar::Algorithm::Myers;
    let ops = similar::capture_diff_slices_deadline(algorithm, &old, &new, Some(deadline));
    let (mut text, mut removed, mut added) = (String::new(), 0, 0);
    // The unchanged lines right before the change.
    let mut same = 0;
    for op in ops {
        let (was, is) = (op.old_range(), op.new_range());
        if op.tag() == similar::DiffTag::Equal {
            same = is.len();
            continue;
        }
        let up = match (was.is_empty(), is.is_empty()) {
            (true, false) => outermost(&new, &is, same),
            (false, true) => outermost(&old, &was, same),
            _ => 0,
        };
        let (was, is) = (was.start - up..was.end - up, is.start - up..is.end - up);
        // As in any unified diff, an empty range names the line before it.
        let start = |r: &std::ops::Range<usize>| r.start + usize::from(!r.is_empty());
        let _ = write!(
            text,
            "@@ -{},{} +{},{} @@",
            start(&was),
            was.len(),
            start(&is),
            is.len()
        );
        let (lines, parent) = match is.is_empty() {
            true => (&old, old_parents[was.start]),
            false => (&new, new_parents[is.start]),
        };
        if let Some(parent) = parent {
            let _ = write!(text, " {}", scope::heading(&lines[parent..], MAX_HEADING));
        }
        text.push('\n');
        removed += was.len() as u64;
        added += is.len() as u64;
        let changed = old[was].iter().map(|line| ('-', line));
        for (sign, line) in changed.chain(new[is].iter().map(|line| ('+', line))) {
            let _ = writeln!(text, "{sign}{line}");
            if text.len() >= whole {
                return None;
            }
        }
    }
    Some(Diff {
        text,
        removed,
        added,
    })
}

/// How many lines to move an added or removed range up, over at most `same`
/// unchanged ones, so that it starts at the outermost element it can: rows
/// that begin alike otherwise give the end of one and the start of the next.
fn outermost(lines: &[&str], range: &std::ops::Range<usize>, same: usize) -> usize {
    let alike = |up: &usize| lines[range.start - up] == lines[range.end - up];
    let most = (1..=same).take_while(alike).last().unwrap_or(0);
    (0..=most)
        .min_by_key(|up| (scope::level(lines[range.start - up]), *up))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shown(tab: &str, revision: u64) -> Shown {
        Shown {
            client: None,
            tab: tab.into(),
            scope: SnapshotScope::default(),
            revision,
        }
    }

    fn scoped(text: &str) -> scope::Scoped {
        scope::apply(text, &SnapshotScope::default())
    }

    /// `rows` list items, each with a button, after a document line.
    fn page(rows: impl IntoIterator<Item = u32>) -> String {
        let mut text = "- document \"Shop\"\n  - list \"Cart\"\n".to_owned();
        for n in rows {
            let _ = writeln!(text, "    - listitem \"Row {n}\"");
            let _ = writeln!(text, "      - button \"Remove {n}\" [ref=e{n}]");
        }
        text
    }

    fn compare(old: &str, new: &str) -> Diff {
        // Time enough on any host, so the changes are always the same.
        diff(old, new, Instant::now() + Duration::from_secs(60)).unwrap()
    }

    fn changes(old: &str, new: &str) -> String {
        compare(old, new).text
    }

    fn start(kept: &Baselines, of: Shown, text: &str) -> String {
        let answer = kept.answer(SNAPSHOT_START, of, scoped(text), Vec::new());
        assert_eq!((&*answer.text, answer.compared), (text, None));
        answer.baseline.unwrap()
    }

    fn reason(answer: &Answer) -> Option<WholeReason> {
        match answer.compared {
            Some(Compared::Whole { reason }) => Some(reason),
            _ => None,
        }
    }

    #[test]
    fn a_change_names_its_lines_and_what_holds_them() {
        let old = page(1..=20);
        let new = page((1..=20).filter(|n| *n != 7)) + "  - button \"Pay\" [ref=e30]\n";
        let answer = compare(&old, &new);
        assert_eq!(
            answer.text,
            "@@ -15,2 +14,0 @@ list \"Cart\"\n\
             -    - listitem \"Row 7\"\n\
             -      - button \"Remove 7\" [ref=e7]\n\
             @@ -42,0 +41,1 @@ document \"Shop\"\n\
             +  - button \"Pay\" [ref=e30]\n"
        );
        assert_eq!((answer.removed, answer.added), (2, 1));
    }

    #[test]
    fn a_row_among_rows_that_begin_alike_is_whole() {
        let row =
            |n: u32| format!("  - listitem\n    - text \"• \"\n    - link \"{n}\" [ref=e{n}]\n");
        let rows = |all: &[u32]| all.iter().map(|n| row(*n)).collect::<String>();
        let (few, more) = (rows(&[1, 2, 4, 5, 6]), rows(&[1, 2, 3, 4, 5, 6]));
        let marked = |sign| {
            row(3)
                .lines()
                .map(|l| format!("{sign}{l}\n"))
                .collect::<String>()
        };
        let (added, removed) = (changes(&few, &more), changes(&more, &few));
        assert_eq!(added, format!("@@ -6,0 +7,3 @@\n{}", marked('+')));
        assert_eq!(removed, format!("@@ -7,3 +6,0 @@\n{}", marked('-')));
    }

    #[test]
    fn a_new_ref_on_the_same_text_is_a_change() {
        let old = page(1..=20);
        let new = old.replace("[ref=e9]", "[ref=e31]");
        assert_eq!(
            changes(&old, &new),
            "@@ -20,1 +20,1 @@ listitem \"Row 9\"\n\
             -      - button \"Remove 9\" [ref=e9]\n\
             +      - button \"Remove 9\" [ref=e31]\n"
        );
    }

    #[test]
    fn a_password_hidden_since_never_shows_in_a_removed_line() {
        let kept = Baselines::default();
        let shows = page(1..=20) + "  - text \"hunter22\"\n  - textbox \"Code\": \"hunter22\"\n";
        // Chromium says what a password field held, whether or not the text
        // is still there.
        let id = start(&kept, shown("t1", 1), &shows);
        let (gone, held) = (page(1..=20), vec!["hunter22".to_owned()]);
        let answer = kept.answer(&id, shown("t1", 1), scoped(&gone), held.clone());
        assert_eq!(reason(&answer), Some(WholeReason::Password));
        assert_eq!(answer.text, gone);
        let next = kept.answer(
            &answer.baseline.unwrap(),
            shown("t1", 1),
            scoped(&page(1..=19)),
            held,
        );
        assert_eq!(reason(&next), None);
        // WebKit and Firefox only mask it.
        let masked = shows.replace("hunter22", SECRET_MARK);
        let answer = kept.answer(&id, shown("t1", 1), scoped(&masked), Vec::new());
        assert_eq!(reason(&answer), Some(WholeReason::Password));
        assert_eq!(answer.text, masked);
    }

    #[test]
    fn a_heading_names_a_control_of_a_nameless_row() {
        let row = |n: u32, price: u32| {
            format!(
                "  - listitem\n    - text \"• \"\n    - link \"Tea {n}\" [ref=e{n}]\n    - text \"${price}\"\n"
            )
        };
        let old: String = (1..=9).map(|n| row(n, 4)).collect();
        let new: String = (1..=9).map(|n| row(n, 4 + u32::from(n == 6))).collect();
        assert_eq!(
            changes(&old, &new),
            "@@ -24,1 +24,1 @@ listitem with link \"Tea 6\"\n-    - text \"$4\"\n+    - text \"$5\"\n"
        );
    }

    #[test]
    fn a_large_flat_page_with_scattered_changes_is_quick() {
        let line = |n: u32, on: bool| {
            let state = if on { "" } else { " [disabled]" };
            format!("- button \"Button {n}\"{state} [ref=e{n}]\n")
        };
        let old: String = (0..100_000).map(|n| line(n, true)).collect();
        let new: String = (0..100_000).map(|n| line(n, n % 20 > 0)).collect();
        let begun = Instant::now();
        // Out of time from the start: the changes may be more, never wrong.
        for deadline in [begun, begun + DIFF_TIME] {
            if let Some(diff) = diff(&old, &new, deadline) {
                assert!(diff.text.len() < new.len());
            }
        }
        // Scanning back to each line's parent took minutes.
        assert!(begun.elapsed() < Duration::from_secs(20));
    }

    #[test]
    fn an_unchanged_page_keeps_its_baseline() {
        let (kept, text) = (Baselines::default(), page(1..=3));
        let id = start(&kept, shown("t1", 1), &text);
        let answer = kept.answer(&id, shown("t1", 1), scoped(&text), Vec::new());
        assert_eq!((&*answer.text, answer.baseline), ("", Some(id)));
        let none = Compared::Changes {
            removed: 0,
            added: 0,
        };
        assert_eq!(answer.compared, Some(none));
        assert_eq!(lock(&kept.0).len(), 1);
    }

    #[test]
    fn a_baseline_that_does_not_compare_says_why_and_starts_anew() {
        let (kept, text) = (Baselines::default(), page(1..=3));
        let id = start(&kept, shown("t1", 1), &text);
        let guest = Shown {
            client: Some("g1".into()),
            ..shown("t1", 1)
        };
        let controls = Shown {
            scope: SnapshotScope {
                interactive: true,
                ..Default::default()
            },
            ..shown("t1", 1)
        };
        for (of, expected) in [
            (shown("t2", 1), WholeReason::UnknownBaseline),
            (guest, WholeReason::UnknownBaseline),
            (shown("t1", 2), WholeReason::Navigated),
            (controls, WholeReason::OtherScope),
        ] {
            let answer = kept.answer(&id, of.clone(), scoped(&text), Vec::new());
            assert_eq!(reason(&answer), Some(expected));
            assert_eq!(answer.text, text);
            let next = kept.answer(&answer.baseline.unwrap(), of, scoped(&text), Vec::new());
            assert_eq!(next.text, "");
        }
        kept.close("t1");
        let answer = kept.answer(&id, shown("t1", 1), scoped(&text), Vec::new());
        assert_eq!(reason(&answer), Some(WholeReason::UnknownBaseline));
    }

    #[test]
    fn a_truncated_snapshot_is_no_baseline() {
        let (kept, text) = (Baselines::default(), page(1..=3));
        let id = start(&kept, shown("t1", 1), &text);
        let limit = |max| SnapshotScope {
            max_items: Some(max),
            ..Default::default()
        };
        for since in [SNAPSHOT_START, &id] {
            let answer = kept.answer(
                since,
                shown("t1", 1),
                scope::apply(&text, &limit(4)),
                Vec::new(),
            );
            assert_eq!(reason(&answer), Some(WholeReason::Truncated));
            assert_eq!((answer.text.lines().count(), answer.baseline), (4, None));
        }
        // A limit the page stays under cuts nothing.
        let fits = scope::apply(&text, &limit(8));
        let answer = kept.answer(SNAPSHOT_START, shown("t1", 1), fits, Vec::new());
        assert!(answer.baseline.is_some());
    }

    #[test]
    fn changes_longer_than_the_page_give_the_page() {
        let kept = Baselines::default();
        let id = start(&kept, shown("t1", 1), &page(1..=20));
        let new = page(21..=40);
        let answer = kept.answer(&id, shown("t1", 1), scoped(&new), Vec::new());
        assert_eq!(reason(&answer), Some(WholeReason::Shorter));
        assert_eq!(answer.text, new);
    }

    #[test]
    fn the_oldest_baselines_expire() {
        let (kept, text) = (Baselines::default(), page(1..=3));
        let first = start(&kept, shown("t1", 1), &text);
        for n in 0..MAX_KEPT {
            start(&kept, shown(&format!("t{n}"), 1), &text);
        }
        let answer = kept.answer(&first, shown("t1", 1), scoped(&text), Vec::new());
        assert_eq!(reason(&answer), Some(WholeReason::UnknownBaseline));

        let large = format!("- text \"{}\"\n", "x".repeat(MAX_BYTES / 3));
        for _ in 0..5 {
            start(&kept, shown("t1", 1), &large);
        }
        let bytes: usize = lock(&kept.0).iter().map(|b| b.text.len()).sum();
        assert!(bytes <= MAX_BYTES && lock(&kept.0).len() == 2);

        let over = scoped(&format!("- text \"{}\"\n", "x".repeat(MAX_BYTES)));
        let answer = kept.answer(SNAPSHOT_START, shown("t1", 1), over, Vec::new());
        assert_eq!(reason(&answer), Some(WholeReason::TooLarge));
        assert_eq!(answer.baseline, None);
    }
}
