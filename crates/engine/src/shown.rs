//! What an app shows of a tab without what the tab's password fields held: the
//! rules of the service for a tab of its own Chromium. The app keeps the values,
//! so it hides them itself ([`crate::Context::hidden_by_app`]).

pub mod traffic;

use std::collections::HashMap;
use std::ops::Range;

use crate::hidden::{Hidden, MIN_COPIED};
use crate::{
    AppWant, Described, Inspected, InspectedChild, InspectedNode, ShownText, unescaped_selector,
};

/// What a hidden value reads, as in the service's replies.
pub const MARK: &str = "[secret]";
/// A shorter value, or start of one, is hidden only as a whole parameter.
const MIN: usize = 4;
/// A longer value is in no host.
const MAX_HOST_BYTES: usize = 1 << 10;
/// What a browser replaces in the name of a download.
const UNNAMED: [char; 9] = ['"', '*', '/', ':', '<', '>', '?', '\\', '|'];
/// How often text is decoded: a URL in a parameter of a URL is encoded twice.
const DECODED: usize = 3;
/// How many characters of the passwords one of a text may be compared with, on
/// average. A text that takes more, as one that repeats the start of a long
/// password does, shows nothing.
const COMPARED: usize = 32;

/// A character of decoded text, and the bytes it was written as.
type Written = (char, Range<usize>);

/// Whether a text ends inside a percent-encoded character: after `bytes` of it,
/// with `rest` of the next one.
fn cut_off(rest: &[Written], bytes: &[u8]) -> bool {
    let begun = match rest {
        [] => true,
        [(first, _)] => *first == '%',
        [(first, _), (digit, _)] => *first == '%' && digit.is_ascii_hexdigit(),
        _ => false,
    };
    begun && std::str::from_utf8(bytes).map_or_else(|e| e.error_len().is_none(), |_| true)
}

/// Percent-decodes `text` once. What decodes to no character stays, but for an
/// escape at the end that is cut off: what comes before it ends there.
fn decode(text: &[Written]) -> Vec<Written> {
    let escape = |at: usize| -> Option<u8> {
        let digit = |i: usize| text.get(at + i)?.0.to_digit(16);
        (text.get(at)?.0 == '%').then_some(())?;
        u8::try_from(digit(1)? * 16 + digit(2)?).ok()
    };
    let mut out = Vec::with_capacity(text.len());
    let mut at = 0;
    while at < text.len() {
        let bytes: Vec<u8> = (0..4).map_while(|i| escape(at + 3 * i)).collect();
        let decoded = (1..=bytes.len()).find_map(|n| {
            let char = std::str::from_utf8(&bytes[..n]).ok()?.chars().next()?;
            Some((char, at + 3 * n))
        });
        let escaped = text[at].0 == '%' && decoded.is_none();
        if escaped && cut_off(&text[at + 3 * bytes.len()..], &bytes) {
            break;
        }
        let (char, next) = decoded.unwrap_or((text[at].0, at + 1));
        out.push((char, text[at].1.start..text[next - 1].1.end));
        at = next;
    }
    out
}

/// Where a parameter, path segment or quoted string ends.
fn ends(next: Option<&Written>) -> bool {
    next.is_none_or(|(c, _)| c.is_whitespace() || "&#/?;=\"'".contains(*c))
}

/// How many characters at the start of `text` are those of `password`, and
/// whether to hide them: all of it, or with `part` the start of it a page sent
/// while it was being typed.
fn found(text: &[Written], starts: bool, password: &[char], part: bool) -> (usize, bool) {
    let same = |(t, p): &(&Written, &char)| t.0 == **p || (t.0 == '+' && **p == ' ');
    let n = text.iter().zip(password).take_while(same).count();
    let whole = n == password.len();
    // `: ` as in an error that says next why the address before it failed.
    let why = text.get(n).is_some_and(|(c, _)| *c == ':') && ends(text.get(n + 1));
    let ended = why || ends(text.get(n));
    let hidden = (n >= MIN && (whole || (part && ended))) || (whole && n > 0 && starts && ended);
    (n, hidden)
}

/// `text` without `passwords`, also where it has them percent- or
/// JSON-encoded, as in a URL.
pub fn hide(text: &str, passwords: &[String]) -> String {
    hide_written(text, passwords, true)
}

/// The address of a page without `passwords`, also as its host has them. Only
/// whole ones: a path can be the start of one.
pub fn hide_address(url: &str, passwords: &[String]) -> String {
    let host = url.find("://").map_or(0, |at| at + 3);
    let end = url[host..]
        .find(['/', '?', '#'])
        .map_or(url.len(), |at| host + at);
    let url = hide_hosts(url, std::iter::once(host..end), passwords);
    hide_written(&url, passwords, false)
}

/// `text` without `passwords` in its `hosts`, which have them in lowercase.
fn hide_hosts(
    text: &str,
    hosts: impl Iterator<Item = Range<usize>>,
    passwords: &[String],
) -> String {
    let mut hidden = Hidden::default();
    let short = passwords.iter().filter(|p| p.len() <= MAX_HOST_BYTES);
    short.for_each(|p| hidden.add(p, MIN_COPIED));
    let hidden = hidden.in_host();
    let (mut out, mut from) = (String::with_capacity(text.len()), 0);
    for host in hosts {
        if let Some(shown) = hidden.redact(&text[host.clone()]) {
            out.push_str(&text[from..host.start]);
            out.push_str(&shown);
            from = host.end;
        }
    }
    out.push_str(&text[from..]);
    out
}

/// Where the hosts of the addresses in `text` are.
fn hosts(text: &str) -> impl Iterator<Item = Range<usize>> + '_ {
    text.match_indices("://").filter_map(|(at, mark)| {
        let start = at + mark.len();
        let ends = |c: char| c.is_whitespace() || "/?#\\\"`<>".contains(c);
        let end = text[start..].find(ends).map_or(text.len(), |n| start + n);
        (start < end).then_some(start..end)
    })
}

/// `text` about a tab as a client may see it, without `passwords`, which are
/// what the tab's password fields held: by the rules of the service, which
/// knows them for a tab of its own Chromium.
pub fn hide_shown(text: &ShownText, passwords: &[String]) -> String {
    let passwords = &with_collapsed(passwords);
    let in_hosts = |text: &str| hide_hosts(text, hosts(text), passwords);
    match text {
        ShownText::Address(url) => hide_address(url, passwords),
        ShownText::Title(title) if passwords.iter().any(|p| p == title.trim()) => MARK.into(),
        // A short one is a word of many titles.
        ShownText::Title(title) => {
            let long = |p: &&String| p.chars().nth(MIN - 1).is_some();
            let long: Vec<_> = passwords.iter().filter(long).cloned().collect();
            hide_written(&in_hosts(title), &long, false)
        }
        ShownText::Error(why) => hide_written(&in_hosts(why), passwords, false),
        // It can be cut off inside one.
        ShownText::Page(said) => hide_written(&in_hosts(said), passwords, true),
    }
}

/// An element as a client may see it: `found` without `passwords`, and
/// without the selectors that have one, which would find nothing.
pub fn hide_inspected(mut found: Inspected, passwords: &[String]) -> Inspected {
    if passwords.is_empty() {
        return found;
    }
    let passwords = &with_collapsed(passwords);
    let show = |text: &str| hide(&hide_hosts(text, hosts(text), passwords), passwords);
    let shows = |css: &str| {
        [css.to_owned(), unescaped_selector(css)]
            .iter()
            .all(|s| show(s) == *s)
    };
    found.url = hide_address(&found.url, passwords);
    found.candidates.retain(|c| shows(&c.selector));
    found.similar.take_if(|s| !shows(&s.selector));
    for name in found.path.iter_mut().filter(|name| !shows(name)) {
        *name = show(&unescaped_selector(name));
    }
    let matched = found.matched.iter_mut().flat_map(|m| &mut m.first);
    for node in matched.chain([&mut found.tree]) {
        hide_node(node, &show);
    }
    found
}

fn hide_node(node: &mut InspectedNode, show: &impl Fn(&str) -> String) {
    node.tag = show(&node.tag);
    let names: Vec<_> = node.attributes.iter().map(|(name, _)| show(name)).collect();
    // The service tells a credential by the name of its attribute.
    // The page's script can have hidden a part of one already.
    let told = (names.iter().zip(&node.attributes))
        .all(|(shown, (name, _))| shown == name && !name.contains(MARK));
    for ((name, value), shown) in node.attributes.iter_mut().zip(names) {
        *name = shown;
        *value = if told { show(value) } else { MARK.to_owned() };
    }
    for child in &mut node.children {
        match child {
            InspectedChild::Text(text) => *text = show(text),
            InspectedChild::Element(node) => hide_node(node, show),
        }
    }
}

/// What a page wants of an app, and the origin it asks from, without what the
/// tab's password fields held: for an app in another process.
pub fn hide_in_request(passwords: &[String], origin: &mut String, want: &mut AppWant) {
    *origin = hide_address(origin, passwords);
    if let AppWant::Download { url, filename } = want {
        *url = hide_address(url, passwords);
        let in_names = passwords.iter().map(|p| p.replace(UNNAMED, "_"));
        let all: Vec<String> = passwords.iter().cloned().chain(in_names).collect();
        // The page can name the file after a short one, which `hide` leaves.
        let stem = filename.rfind('.').unwrap_or(filename.len());
        if stem > 0 && all.iter().any(|password| *password == filename[..stem]) {
            filename.replace_range(..stem, MARK);
        }
        *filename = hide(filename, &all);
    }
}

fn hide_written(text: &str, passwords: &[String], part: bool) -> String {
    let mut wanted: Vec<Vec<char>> = Vec::new();
    for password in passwords {
        // One that is longer than the text is not in it. A page can fill in
        // megabytes.
        let end = password.char_indices().nth(text.len() + 1);
        let password = end.map_or(&**password, |(end, _)| &password[..end]);
        let json = serde_json::Value::from(password).to_string();
        let json = &json[1..json.len() - 1];
        wanted.push(password.chars().collect());
        if json != password {
            wanted.push(json.chars().collect());
        }
    }
    // Most characters start none of them.
    let mut starting: HashMap<char, Vec<&[char]>> = HashMap::new();
    for password in &wanted {
        if let Some(first) = password.first() {
            starting.entry(*first).or_default().push(password);
            if *first == ' ' {
                starting.entry('+').or_default().push(password);
            }
        }
    }
    if starting.is_empty() {
        return text.to_owned();
    }
    // A page chooses the text and the passwords, and could have a thread compare
    // the one with the other for minutes.
    let mut left = (text.len() * COMPARED + (64 << 10)).min(64 << 20);
    let mut hidden: Vec<Range<usize>> = Vec::new();
    let mut read: Vec<Written> = text
        .char_indices()
        .map(|(at, c)| (c, at..at + c.len_utf8()))
        .collect();
    for _ in 0..=DECODED {
        // Also inside one that was found: another can start there and end later.
        for at in 0..read.len() {
            let starts = at == 0 || ends(read.get(at - 1));
            for password in starting.get(&read[at].0).into_iter().flatten() {
                let (n, hides) = found(&read[at..], starts, password, part);
                let Some(rest) = left.checked_sub(n + 1) else {
                    return MARK.to_owned();
                };
                left = rest;
                if hides {
                    hidden.push(read[at].1.start..read[at + n - 1].1.end);
                }
            }
        }
        let next = decode(&read);
        if next.len() == read.len() {
            break;
        }
        read = next;
    }
    marked(text, hidden)
}

/// `text` with a mark for each run of `hidden`.
fn marked(text: &str, mut hidden: Vec<Range<usize>>) -> String {
    hidden.sort_by_key(|range| range.start);
    let (mut out, mut from) = (String::new(), 0);
    for range in hidden {
        if range.start >= from {
            out.push_str(&text[from..range.start]);
            out.push_str(MARK);
        }
        from = from.max(range.end);
    }
    out.push_str(&text[from..]);
    out
}

/// What `describe.js` read of an element, for the journal, without each text
/// that has one of `passwords`: next to a mark can be the rest of a secret that
/// only the service knows. With `cut`, also one that can end in the start of
/// a password.
pub fn hide_described(described: Described, cut: bool, passwords: &[String]) -> Described {
    let mut hidden = Hidden::default();
    for password in passwords {
        hidden.add(password, MIN_COPIED);
        hidden.add(&collapsed(password), MIN_COPIED);
    }
    if hidden.is_empty() {
        return described;
    }
    let hide = |text: Option<String>| {
        text.map(|text| {
            let shown = match cut {
                true => hidden.redact_cut(&text),
                false => hidden.redact(&text),
            };
            shown.map_or(text, |_| MARK.to_owned())
        })
    };
    Described {
        label: hide(described.label),
        text: hide(described.text),
        test_id: hide(described.test_id),
    }
}

/// `passwords`, also as a browser shows them in a title and most other text.
fn with_collapsed(passwords: &[String]) -> Vec<String> {
    let mut all: Vec<_> = passwords.iter().map(|p| collapsed(p)).collect();
    all.retain(|p| !p.is_empty());
    all.extend_from_slice(passwords);
    all.sort_unstable();
    all.dedup();
    all
}

/// `value` with white space as the page's scripts write it: what `\s` matches
/// in JavaScript.
pub fn collapsed(value: &str) -> String {
    let space = |c: char| (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}';
    let words = value.split(space).filter(|word| !word.is_empty());
    words.collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A page chooses both. The app does this while it answers WebKit.
    #[test]
    fn a_text_that_repeats_a_long_password_takes_no_time() {
        let started = std::time::Instant::now();
        let text = "ab".repeat(1 << 19);
        for password in ["ab".repeat(1 << 18), format!("{}!", "ab".repeat(1 << 18))] {
            assert_eq!(hide(&text, &[password]), MARK);
        }
        // Many that start alike do not hide an ordinary text.
        let held: Vec<_> = (0..16).map(|n| format!("e{n:04}")).collect();
        let text = "These sentences are the ones people see. ".repeat(1 << 12);
        assert_eq!(hide(&text, &held), text);
        let took = started.elapsed();
        assert!(took < std::time::Duration::from_secs(20), "{took:?}");
    }

    #[test]
    fn a_reply_about_a_tab_shows_no_password() {
        let held = ["Hunter22", "Password1", "ab", "22Bravo", "Aqua  River"];
        let held = held.map(str::to_owned);
        for (text, shown) in [
            (
                ShownText::Address("https://hunter22.a.test/Password?q=Hunter%322&k=ab".into()),
                "https://[secret].a.test/Password?q=[secret]&k=[secret]",
            ),
            // What a browser calls a page without a title.
            (
                ShownText::Address("hunter22.a.test/#Hunter22".into()),
                "[secret].a.test/#[secret]",
            ),
            (ShownText::Title("Hunter22: ab c".into()), "[secret]: ab c"),
            (ShownText::Title("ab".into()), "[secret]"),
            (ShownText::Title("At Aqua River".into()), "At [secret]"),
            (ShownText::Title("Hunter22Bravo!".into()), "[secret]!"),
            // A label is also the start of a password.
            (ShownText::Title("Password".into()), "Password"),
            (
                ShownText::Error("cannot open \"http://hunter22.test/#Hunter22\"".into()),
                "cannot open \"http://[secret].test/#[secret]\"",
            ),
            (
                ShownText::Error("http://a.test/?q=ab: net::ERR_FAILED".into()),
                "http://a.test/?q=[secret]: net::ERR_FAILED",
            ),
            (
                ShownText::Error("no element is named hunter22".into()),
                "no element is named hunter22",
            ),
            (
                ShownText::Page("Hunter22 at https://hunter22.test".into()),
                "[secret] at https://[secret].test",
            ),
        ] {
            assert_eq!(hide_shown(&text, &held), shown, "{text:?}");
            assert_eq!(hide_shown(&text, &[]), text.text());
        }
    }

    #[test]
    fn an_inspected_element_shows_no_password_and_no_selector_with_one() {
        let element = r##"{"status": "ok", "inspected": {
            "url": "https://a.test/#Hunter22", "place": "document",
            "path": ["main", "button#k-Hunter22"],
            "tree": {"tag": "button", "attributes": [["data-k", "k-Hunter22"]], "omitted": 0,
                "children": ["Use Hunter22", {"tag": "b", "attributes": [], "omitted": 0,
                    "children": ["Hunter22"]}]},
            "candidates": [
                {"kind": "id", "selector": "#k-Hunter22", "matches": 1, "unique": true, "generated": false},
                {"kind": "attribute", "selector": "[k=\\48 unter22]", "matches": 1, "unique": true, "generated": false},
                {"kind": "structure", "selector": "main > button", "matches": 1, "unique": true, "generated": false}
            ],
            "hides_name": false, "similar": {"selector": ".Hunter22", "matches": 2}, "matched": null
        }}"##;
        let target = crate::InspectTarget::Selector("button".into());
        let found = crate::parse_inspected(element, &target);
        let shown = hide_inspected(found.unwrap().unwrap(), &["Hunter22".to_owned()]);
        assert!(shown.similar.is_none());
        let selectors: Vec<_> = shown.candidates.iter().map(|c| &*c.selector).collect();
        assert_eq!(selectors, ["main > button"]);
        assert_eq!(shown.path, ["main", "button#k-[secret]"]);
        let shown = shown.to_json();
        assert!(!shown.contains("unter"), "{shown}");
        assert_eq!(shown.matches("[secret]").count(), 5, "{shown}");

        // Without its name, the service would not take the token for one.
        let token = [("name", "csrf-token"), ("content", "Zx81kk")];
        let mut meta = InspectedNode {
            tag: "meta".into(),
            attributes: token.map(|(n, v)| (n.into(), v.into())).to_vec(),
            children: vec![],
            omitted: 0,
        };
        let mut hidden_before = meta.clone();
        hidden_before.attributes[0].0 = MARK.into();
        hide_node(&mut meta, &|text| hide(text, &["name".to_owned()]));
        hide_node(&mut hidden_before, &str::to_owned);
        for node in [meta, hidden_before] {
            assert!(node.attributes.iter().all(|(_, value)| value == MARK));
        }
    }

    #[test]
    fn a_description_hides_a_password_and_one_cut_off_whole() {
        for (cut, text) in [(true, "[secret]"), (false, "At Hunter")] {
            let described = Described {
                label: Some("Copy Hunter22".into()),
                text: Some("At Hunter".into()),
                test_id: Some("Hunters".into()),
            };
            let shown = hide_described(described, cut, &["Hunter22".into()]);
            assert_eq!(shown.label.as_deref(), Some("[secret]"));
            assert_eq!(shown.text.as_deref(), Some(text));
            assert_eq!(shown.test_id.as_deref(), Some("Hunters"));
        }
    }

    #[test]
    fn a_password_is_hidden_however_the_page_wrote_it() {
        let passwords = ["w&rd +1/é\"x".to_owned()];
        for (url, shown) in [
            (
                "http://a/?f=w%26rd+%2B1%2F%C3%A9%22x&b=1",
                "http://a/?f=[secret]&b=1",
            ),
            (
                "http://a/?f=w&rd%20+1/%C3%A9%22x#top",
                "http://a/?f=[secret]#top",
            ),
            (
                "http://a/w%26rd%20%2B1%2F%C3%A9%22x/b",
                "http://a/[secret]/b",
            ),
            (
                "http://a/?to=http%3A%2F%2Fb%2F%3Ff%3Dw%2526rd%2520%252B1%252F%25C3%25A9%2522x",
                "http://a/?to=http%3A%2F%2Fb%2F%3Ff%3D[secret]",
            ),
            (
                "http://a/?j={%22p%22:%22w%26rd%20%2B1%2F%C3%A9\\%22x%22}",
                "http://a/?j={%22p%22:%22[secret]%22}",
            ),
            // Sent while it was being typed, or cut off.
            ("http://a/?f=w%26rd&b=1", "http://a/?f=[secret]&b=1"),
            ("http://a/?f=w%26rd+%2B …", "http://a/?f=[secret] …"),
            ("http://a/?f=w%26r&b=%zz%", "http://a/?f=w%26r&b=%zz%"),
            // Cut off inside an escape.
            ("http://a/?f=w%26rd%2", "http://a/?f=[secret]%2"),
            ("http://a/?f=w%26rd%20%2B1%2F%C3", "http://a/?f=[secret]%C3"),
            ("http://a/?f=w%2526rd%25", "http://a/?f=[secret]%25"),
            ("http://a/?f=w%2526rd%252", "http://a/?f=[secret]%252"),
            ("w&rd +1/é\\", "[secret]"),
        ] {
            assert_eq!(hide(url, &passwords), shown, "{url}");
        }
    }

    #[test]
    fn a_short_password_is_hidden_only_as_a_whole_parameter() {
        let passwords = ["ab".to_owned(), "hunter22".to_owned(), String::new()];
        let url = "http://ab.c/about?f=ab&g=abc&h=hunter22x&i=hunted";
        let shown = "http://ab.c/about?f=[secret]&g=abc&h=[secret]x&i=hunted";
        assert_eq!(hide(url, &passwords), shown);
        assert_eq!(hide(url, &[]), url);
    }

    #[test]
    fn a_request_for_a_file_leaves_no_password_to_another_process() {
        let mut origin = "https://hunter22.shop.example".to_owned();
        let mut want = AppWant::Download {
            url: "https://shop.example/r?p=Hunter%2F22".into(),
            filename: "Hunter_22.csv".into(),
        };
        let passwords = ["Hunter/22".to_owned(), "Hunter22".to_owned()];
        hide_in_request(&passwords, &mut origin, &mut want);
        assert_eq!(origin, "https://[secret].shop.example");
        let hidden = AppWant::Download {
            url: "https://shop.example/r?p=[secret]".into(),
            filename: "[secret].csv".into(),
        };
        assert_eq!(want, hidden);
        let mut named = AppWant::Download {
            url: String::new(),
            filename: "abc.txt".into(),
        };
        hide_in_request(&["abc".to_owned()], &mut origin, &mut named);
        let hidden = AppWant::Download {
            url: String::new(),
            filename: "[secret].txt".into(),
        };
        assert_eq!(named, hidden);
        let (mut same, mut files) = (
            "https://shop.example".to_owned(),
            AppWant::Files { multiple: true },
        );
        hide_in_request(&passwords, &mut same, &mut files);
        assert_eq!(same, "https://shop.example");
    }
}
