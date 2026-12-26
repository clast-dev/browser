//! How an engine hides password values in the text of a snapshot. The service
//! uses it to know what is left of a workflow's secret that shares a part with
//! one.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, HashSet};

/// The shortest earlier password that is hidden inside a longer text. Shorter,
/// it would take letters off ordinary text for as long as the tab is open: the
/// rule of the service's replies about traffic.
pub const MIN_COPIED: usize = 4;

const MARK: &str = "[secret]";

/// How many bytes one snapshot may search for its passwords, each value
/// counted: a page chooses both, and could hold a thread for seconds. It takes
/// a few hundred values on a page of hundreds of kilobytes to get there.
const MAX_SEARCHED: usize = 64 << 20;

/// The most characters a host has. Encoding a longer value takes long, and a
/// page can fill in thousands.
const MAX_HOST: usize = 253;

/// What a byte of [`Hidden::leftovers`] counts as, as its caller keeps it and
/// looks for it in turn.
const LEFTOVER_COST: usize = 32;

/// Password values to hide in page text.
#[derive(Default)]
pub struct Hidden {
    anywhere: HashSet<String>,
    /// Hidden only where one is all of a text.
    whole: HashSet<String>,
    searched: Cell<usize>,
}

/// Where a value starts in a text, and where the longest there ends.
type Matches = BTreeMap<usize, usize>;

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

    /// The values that are hidden inside a longer text, in order.
    pub fn into_inside(self) -> Vec<String> {
        let mut values: Vec<_> = self.anywhere.into_iter().collect();
        values.sort_unstable();
        values
    }

    /// Hides [`Self::into_inside`] of another again, as they are: a form of one can
    /// be too short to be hidden there. What `before` searched counts here too.
    pub fn again(inside: &[String], before: &Self) -> Self {
        Self {
            anywhere: inside.iter().cloned().collect(),
            whole: HashSet::new(),
            searched: before.searched.clone(),
        }
    }

    /// The values as the host of an address has them.
    pub fn in_host(&self) -> Self {
        let forms = |all: &HashSet<String>| all.iter().flat_map(|v| host_forms(v)).collect();
        Self {
            anywhere: forms(&self.anywhere),
            whole: forms(&self.whole),
            searched: self.searched.clone(),
        }
    }

    /// `None` for a text that holds none of the values. Past
    /// [`MAX_SEARCHED`], no text shows.
    pub fn redact(&self, text: &str) -> Option<String> {
        if self.whole.contains(text.trim()) {
            return Some(MARK.into());
        }
        let Some(matches) = self.matches(text) else {
            return Some(MARK.into());
        };
        (!matches.is_empty()).then(|| marked(text, matches))
    }

    /// [`Self::redact`] for a text that was cut off, or is put together from
    /// texts that were: also without the start of a value, of [`MIN_COPIED`]
    /// characters or more, where one of them can end.
    pub fn redact_cut(&self, text: &str) -> Option<String> {
        if self.whole.contains(text.trim()) {
            return Some(MARK.into());
        }
        let found = self.matches(text).and_then(|mut matches| {
            self.add_starts(text, &mut matches)?;
            Some(matches)
        });
        let Some(matches) = found else {
            return Some(MARK.into());
        };
        (!matches.is_empty()).then(|| marked(text, matches))
    }

    /// `None` past [`MAX_SEARCHED`].
    fn add_starts(&self, text: &str, matches: &mut Matches) -> Option<()> {
        for value in &self.anywhere {
            let Some((last, char)) = value.char_indices().nth(MIN_COPIED - 1) else {
                continue;
            };
            if !self.search(text.len()) {
                return None;
            }
            for start in occurrences(text, &value[..last + char.len_utf8()]) {
                let pairs = text[start..].bytes().zip(value.bytes());
                let same = pairs.take_while(|(t, v)| t == v).count();
                if !self.search(same) {
                    return None;
                }
                let mut stop = start + same;
                while !text.is_char_boundary(stop) {
                    stop -= 1;
                }
                // `\u{FFFD}`: cut inside a character.
                let ends = |c: char| c.is_whitespace() || c == '\u{FFFD}';
                if text[stop..].chars().next().is_none_or(ends) {
                    let end = matches.entry(start).or_insert(0);
                    *end = (*end).max(stop);
                }
            }
        }
        Some(())
    }

    /// What [`Self::redact`] can leave of `secret` inside a longer text, where
    /// a value can also end in the secret's start or start in its end. `None`
    /// past [`MAX_SEARCHED`]: then there may be more.
    pub fn leftovers(&self, secret: &str) -> Option<BTreeSet<String>> {
        if self.anywhere.is_empty() {
            return Some(BTreeSet::new());
        }
        let inside = self.matches(secret)?;
        let start = Overlaps::new(secret.bytes());
        let end = Overlaps::new(secret.bytes().rev());
        // `0` for a side that no value overlaps.
        let mut starts = BTreeSet::from([0]);
        let mut ends = BTreeSet::from([0]);
        // A mark that is there takes what it shares with a value along.
        for value in self.anywhere.iter().map(String::as_str).chain([MARK]) {
            // The rest of a longer value is outside the secret.
            let near = value.len().min(secret.len());
            if !self.search(near) {
                return None;
            }
            starts.extend(start.with_end_of(value.bytes().skip(value.len() - near)));
            ends.extend(end.with_end_of(value.bytes().take(near).rev()));
        }
        let mut left = BTreeSet::new();
        for from_start in starts {
            for from_end in &ends {
                let mut matches = inside.clone();
                for (at, stop) in [(0, from_start), (secret.len() - from_end, secret.len())] {
                    if at < stop {
                        let end = matches.entry(at).or_insert(0);
                        *end = (*end).max(stop);
                    }
                }
                if matches.is_empty() {
                    continue;
                }
                if !self.search(secret.len() * LEFTOVER_COST) {
                    return None;
                }
                let text = marked(secret, matches);
                if !text.split(MARK).all(str::is_empty) {
                    left.insert(text);
                }
            }
        }
        Some(left)
    }

    /// Every match, also one that overlaps another of the same value: which
    /// ones there are must not depend on the text before them. `None` past
    /// [`MAX_SEARCHED`].
    fn matches(&self, text: &str) -> Option<Matches> {
        let mut matches = Matches::new();
        // A searcher costs the value's length to set up.
        for value in self.anywhere.iter().filter(|v| v.len() <= text.len()) {
            if !self.search(text.len()) {
                return None;
            }
            for start in occurrences(text, value) {
                if !self.search(value.len()) {
                    return None;
                }
                let end = matches.entry(start).or_insert(0);
                *end = (*end).max(start + value.len());
            }
        }
        Some(matches)
    }

    /// `false` once the budget is spent. It stays so: a shorter text does not
    /// show either.
    fn search(&self, bytes: usize) -> bool {
        let searched = self.searched.get() + bytes;
        self.searched.set(searched.min(MAX_SEARCHED));
        searched <= MAX_SEARCHED
    }
}

fn marked(text: &str, mut matches: Matches) -> String {
    // A mark that is there stays as it is, also for the password `secret`.
    for (start, mark) in text.match_indices(MARK) {
        let end = matches.entry(start).or_insert(0);
        *end = (*end).max(start + mark.len());
    }
    let mut out = String::new();
    let mut end = 0;
    for (start, stop) in matches {
        if start >= end {
            out.push_str(&text[end..start]);
            out.push_str(MARK);
        }
        end = end.max(stop);
    }
    out.push_str(&text[end..]);
    out
}

/// How much of a text's start other texts end with, found in one pass over
/// each (Knuth, Morris and Pratt): a page can make both long and repetitive.
struct Overlaps {
    text: Vec<u8>,
    /// For each start of `text`, the longest shorter one it ends with.
    shorter: Vec<usize>,
}

impl Overlaps {
    fn new(text: impl Iterator<Item = u8>) -> Self {
        let mut this = Self {
            text: text.collect(),
            shorter: Vec::new(),
        };
        for i in 0..this.text.len() {
            let longest = match i {
                0 => 0,
                _ => this.next(this.shorter[i - 1], this.text[i]),
            };
            this.shorter.push(longest);
        }
        this
    }

    /// The longest start of `text` that is there once `byte` follows `len`
    /// bytes of it.
    fn next(&self, mut len: usize, byte: u8) -> usize {
        while self.text.get(len) != Some(&byte) {
            if len == 0 {
                return 0;
            }
            len = self.shorter[len - 1];
        }
        len + 1
    }

    /// The length of each start of `text`, short of all of it, that `other`
    /// ends with.
    fn with_end_of(&self, other: impl Iterator<Item = u8>) -> impl Iterator<Item = usize> {
        let longest = other.fold(0, |len, byte| self.next(len, byte));
        let shorter = |len: &usize| Some(self.shorter[len.checked_sub(1)?]);
        std::iter::successors(Some(longest), shorter)
            .filter(|len| (1..self.text.len()).contains(len))
    }
}

/// `value` as the host of an address can have it: in lowercase, with letters
/// outside ASCII encoded, which works for whole labels only, and as a browser
/// shows the encoded ones, which can be other characters than were typed.
pub fn host_forms(value: &str) -> impl Iterator<Item = String> + use<> {
    // More of the host follows a value: alone, one that ends in a number would
    // have to be an IP address.
    const REST: &str = ".a";
    let encodes = !value.is_ascii() && value.chars().nth(MAX_HOST).is_none();
    let host = match encodes.then(|| url::Host::parse(&format!("{value}{REST}"))) {
        Some(Ok(url::Host::Domain(host))) => Some(host),
        _ => None,
    };
    // Encoding drops invisible characters: what is left of them can be a letter
    // that any host has.
    let least = value.chars().take(MIN_COPIED).count();
    let shown = host.as_deref().map(url::quirks::domain_to_unicode);
    let mut forms = vec![value.to_lowercase()];
    for host in [host, shown].into_iter().flatten() {
        if let Some(form) = host.strip_suffix(REST)
            && form.chars().count() >= least
            && !forms.iter().any(|f| f == form)
        {
            forms.push(form.to_owned());
        }
    }
    forms.into_iter()
}

/// Where `needle` starts in `s`, overlapping occurrences included.
pub fn occurrences<'a>(s: &'a str, needle: &'a str) -> impl Iterator<Item = usize> + 'a {
    // A searcher costs the needle's length to set up: none for a needle
    // longer than the text, as for the many short pieces of a URL.
    let mut from = if needle.len() > s.len() {
        s.len() + 1
    } else {
        0
    };
    std::iter::from_fn(move || {
        let at = from + s.get(from..)?.find(needle)?;
        // On to the next character, not past the match.
        from = at + s[at..].chars().next().map_or(1, char::len_utf8);
        Some(at)
    })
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
        assert_eq!(hidden.leftovers("b"), None);
    }

    #[test]
    fn a_text_cut_off_inside_a_value_does_not_show_its_start() {
        let mut hidden = Hidden::default();
        for value in ["Hunt", "Hunter22", "naïveté-9", "ab"] {
            hidden.add(value, MIN_COPIED);
        }
        for (text, shown) in [
            // The shorter value leaves no part of the longer one.
            ("Your Hunter", Some("Your [secret]")),
            ("Your Hunter at naïvet", Some("Your [secret] at [secret]")),
            ("Your naïv\u{FFFD}", Some("Your [secret]\u{FFFD}")),
            ("Your Hunters", Some("Your [secret]ers")),
            ("Your naï or Hun", None),
        ] {
            assert_eq!(hidden.redact_cut(text).as_deref(), shown, "{text}");
        }
        // As long as the text is not cut off, the start of one is a word.
        assert_eq!(hidden.redact("Your naïvet"), None);
    }

    #[test]
    fn the_starts_of_repetitive_values_are_looked_for_a_bounded_time() {
        let mut hidden = Hidden::default();
        for n in 0..256 {
            hidden.add(&format!("{}{n}", "a".repeat(4 << 10)), MIN_COPIED);
        }
        let text = format!("{}b", "a".repeat(2 << 10));
        let shown: Vec<_> = (0..240).map(|_| hidden.redact_cut(&text)).collect();
        assert_eq!(hidden.searched.get(), MAX_SEARCHED);
        assert_eq!(shown[239].as_deref(), Some(MARK));
    }

    /// Every short text around every short secret, for passwords that overlap
    /// it, themselves and each other.
    #[test]
    fn what_is_left_of_a_secret_is_known_whatever_is_around_it() {
        let texts = |max: u32| {
            (0..=max).flat_map(|len| {
                (0..1_u32 << len).map(move |bits| {
                    let letter = |i| if bits >> i & 1 == 0 { 'a' } else { 'ü' };
                    (0..len).map(letter).collect::<String>()
                })
            })
        };
        let around: Vec<_> = texts(3).collect();
        for passwords in [
            &["aüa"][..],
            &["üü", "aa"],
            &["aüü", "üaa"],
            &["üaü", "aaüa"],
            &["aaaa"],
            &["üaüaüaüüa"],
        ] {
            let mut hidden = Hidden::default();
            passwords.iter().for_each(|p| hidden.add(p, 1));
            for secret in texts(5).filter(|s| !s.is_empty()) {
                let left = hidden.leftovers(&secret).unwrap();
                for (before, after) in around
                    .iter()
                    .flat_map(|b| around.iter().map(move |a| (b, a)))
                {
                    let page = format!("{before}{secret}{after}");
                    let secret_at = before.len()..before.len() + secret.len();
                    let mut there = Matches::new();
                    for (start, end) in hidden.matches(&page).unwrap() {
                        let clip =
                            |at: usize| at.clamp(secret_at.start, secret_at.end) - before.len();
                        if clip(start) < clip(end) {
                            let stop = there.entry(clip(start)).or_insert(0);
                            *stop = clip(end).max(*stop);
                        }
                    }
                    let shown = marked(&secret, there);
                    assert!(
                        shown == secret
                            || shown.split(MARK).all(str::is_empty)
                            || left.contains(&shown),
                        "{passwords:?} in {before}|{secret}|{after}: {shown}, {left:?}"
                    );
                }
            }
        }
    }

    /// A page can write the mark itself, over an end of the secret.
    #[test]
    fn what_is_left_of_a_secret_that_a_mark_overlaps_is_known() {
        for (secret, password, page) in [
            ("et]-api-key-9999", "t]-api", "[secret]-api-key-9999"),
            ("api-key-9999-[s", "9999-[", "api-key-9999-[secret]"),
        ] {
            let mut hidden = Hidden::default();
            hidden.add(password, MIN_COPIED);
            let shown = hidden.redact(page).unwrap();
            let left = hidden.leftovers(secret).unwrap();
            assert!(left.contains(&shown), "{shown}, {left:?}");
        }
    }

    #[test]
    fn a_host_has_letters_outside_ascii_encoded() {
        for (value, forms) in [
            ("Hunter22", &["hunter22"][..]),
            ("1234", &["1234"]),
            ("BÜcher", &["bücher", "xn--bcher-kva"]),
            ("a b/ü", &["a b/ü"]),
            (
                "Bu\u{308}cher",
                &["bu\u{308}cher", "xn--bcher-kva", "bücher"],
            ),
            (
                "Bu\u{308}cher.22",
                &["bu\u{308}cher.22", "xn--bcher-kva.22", "bücher.22"],
            ),
            ("\u{212a}elvin", &["kelvin"]),
            ("\u{ad}\u{ad}\u{ad}a", &["\u{ad}\u{ad}\u{ad}a"]),
            ("\u{ad}\u{ad}\u{ad}ü", &["\u{ad}\u{ad}\u{ad}ü", "xn--tda"]),
        ] {
            assert_eq!(host_forms(value).collect::<Vec<_>>(), forms);
        }
        assert_eq!(host_forms(&"ü.".repeat(200)).count(), 1);
    }
}
