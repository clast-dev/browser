//! What the tab's password fields held, hidden in what the tab recorded and
//! in what its page shows. On Chromium the service hides them. Here a person
//! types them, so they stay in this process, as their sign-ins do
//! ([`crate::sign_in`]).

use std::cell::RefCell;
use std::ops::Range;

use clast_browser_engine::hidden::{Hidden, MIN_COPIED, occurrences};
use clast_browser_engine::passwords::{self, BINDING, Passwords, WATCH, WORLD};
use clast_browser_engine::{Described, HeldByApp, PageSnapshot, from_page_json};
use objc2::rc::Retained;
use objc2::runtime::{NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{DefinedClass, MainThreadOnly, define_class, msg_send};
use objc2_foundation::NSString;
use objc2_web_kit::{
    WKContentWorld, WKScriptMessage, WKScriptMessageHandler, WKUserContentController, WKUserScript,
    WKUserScriptInjectionTime, WKWebViewConfiguration,
};

/// What a hidden value reads, as in the service's replies.
const MARK: &str = "[secret]";
/// A shorter value, or start of one, is hidden only as a whole parameter.
const MIN: usize = 4;
/// A longer value is in no host.
const MAX_HOST_BYTES: usize = 1 << 10;
/// How much of a value can be the start that a cut text ends in: a name is put
/// together from 8 texts of 256 characters.
const MAX_START: usize = 4 << 10;
/// How often text is decoded: a URL in a parameter of a URL is encoded twice.
const DECODED: usize = 3;

define_class!(
    // SAFETY: NSObject permits subclassing and WebKit delivers script
    // messages to this view's handler on the AppKit main thread.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = RefCell<Passwords>]
    pub(super) struct PasswordHandler;

    unsafe impl NSObjectProtocol for PasswordHandler {}

    unsafe impl WKScriptMessageHandler for PasswordHandler {
        #[unsafe(method(userContentController:didReceiveScriptMessage:))]
        fn receive(&self, _: &WKUserContentController, message: &WKScriptMessage) {
            // SAFETY: the message's body belongs to WebKit and is read during
            // this main-thread callback.
            let body = unsafe { message.body() };
            if let Some(body) = body.downcast_ref::<NSString>() {
                self.ivars().borrow_mut().record(&body.to_string());
            }
        }
    }
);

impl PasswordHandler {
    /// Follow the password fields of every frame in the view built from
    /// `config`.
    pub(super) fn install(config: &WKWebViewConfiguration) -> Retained<Self> {
        let mtm = config.mtm();
        let this = Self::alloc(mtm).set_ivars(RefCell::default());
        let source = format!(
            "const {BINDING} = (report) => \
             window.webkit.messageHandlers.{BINDING}.postMessage(report);\n{WATCH}"
        );
        // SAFETY: the configuration is being built on the AppKit thread. The
        // script and its handler live in a world of their own; the controller
        // retains the handler.
        unsafe {
            let handler: Retained<Self> = msg_send![super(this), init];
            let world = WKContentWorld::worldWithName(&NSString::from_str(WORLD), mtm);
            let controller = config.userContentController();
            controller.addScriptMessageHandler_contentWorld_name(
                ProtocolObject::from_ref(&*handler),
                &world,
                &NSString::from_str(BINDING),
            );
            let script = WKUserScript::initWithSource_injectionTime_forMainFrameOnly_inContentWorld(
                WKUserScript::alloc(mtm),
                &NSString::from_str(&source),
                WKUserScriptInjectionTime::AtDocumentStart,
                false,
                &world,
            );
            controller.addUserScript(&script);
            handler
        }
    }

    pub(super) fn held(&self) -> Passwords {
        self.ivars().borrow().clone()
    }

    /// What the fields held, with `seen` of what they hold now.
    pub(super) fn held_with(&self, seen: Vec<String>) -> Vec<String> {
        let mut held = self.ivars().borrow_mut();
        held.seen(seen);
        held.values()
    }

    pub(super) fn restore(&self, earlier: Passwords) {
        self.ivars().borrow_mut().restore(earlier);
    }
}

/// A character of decoded text, and the bytes it was written as.
type Written = (char, Range<usize>);

/// Percent-decodes `text` once. What decodes to no character stays.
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

/// How many characters at the start of `text` to hide for `password`: all of
/// it, or with `part` the start of it a page sent while it was being typed.
fn found(text: &[Written], starts: bool, password: &[char], part: bool) -> Option<usize> {
    let same = |(t, p): &(&Written, &char)| t.0 == **p || (t.0 == '+' && **p == ' ');
    let n = text.iter().zip(password).take_while(same).count();
    let whole = n == password.len();
    let ended = ends(text.get(n));
    let hidden = (n >= MIN && (whole || (part && ended))) || (whole && n > 0 && starts && ended);
    hidden.then_some(n)
}

/// `text` without `passwords`, also where it has them percent- or
/// JSON-encoded, as in a URL.
pub(super) fn hide(text: &str, passwords: &[String]) -> String {
    hide_written(text, passwords, true)
}

/// The address of a page without `passwords`, also as its host has them. Only
/// whole ones: a path can be the start of one.
fn hide_address(url: &str, passwords: &[String]) -> String {
    let mut in_host = Hidden::default();
    let short = passwords.iter().filter(|p| p.len() <= MAX_HOST_BYTES);
    short.for_each(|p| in_host.add(p, MIN_COPIED));
    let host = url.find("://").map_or(0, |at| at + 3);
    let end = url[host..]
        .find(['/', '?', '#'])
        .map_or(url.len(), |at| host + at);
    let shown = in_host.in_host().redact(&url[host..end]);
    let host = shown.map(|shown| format!("{}{shown}{}", &url[..host], &url[end..]));
    hide_written(host.as_deref().unwrap_or(url), passwords, false)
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
    if wanted.is_empty() {
        return text.to_owned();
    }
    let mut hidden: Vec<Range<usize>> = Vec::new();
    let mut read: Vec<Written> = text
        .char_indices()
        .map(|(at, c)| (c, at..at + c.len_utf8()))
        .collect();
    for _ in 0..=DECODED {
        let mut at = 0;
        while at < read.len() {
            let starts = at == 0 || ends(read.get(at - 1));
            let longest = wanted
                .iter()
                .filter_map(|password| found(&read[at..], starts, password, part))
                .max();
            if let Some(n) = longest {
                hidden.push(read[at].1.start..read[at + n - 1].1.end);
            }
            at += longest.unwrap_or(1);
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

/// A snapshot as the page's script wrote it.
pub(super) struct Projected {
    pub(super) url: String,
    pub(super) text: String,
    pub(super) revision: u64,
    /// The texts that were cut off: a line, and which of its JSON strings.
    pub(super) cut: Vec<(usize, usize)>,
    /// What the page's password fields hold now.
    pub(super) fields: Vec<String>,
}

impl Projected {
    /// The snapshot without what the tab's password fields held, `passwords`,
    /// or hold now, by the rules of the Chromium engine.
    pub(super) fn without(self, passwords: Vec<String>) -> PageSnapshot {
        let mut hidden = Hidden::default();
        for (values, min) in [(&passwords, MIN_COPIED), (&self.fields, 1)] {
            for value in values {
                hidden.add(value, min);
                hidden.add(&collapsed(value), min);
            }
        }
        let mut values = passwords;
        values.extend(self.fields);
        values.sort_unstable();
        values.dedup();
        let (shown_url, text) = if hidden.is_empty() {
            (self.url.clone(), self.text)
        } else {
            let starts = starts(&values);
            let lines = self.text.split_inclusive('\n').enumerate();
            let lines = lines.map(|(i, line)| {
                in_quotes(line, |at, text| {
                    let shown = hidden.redact(text);
                    if self.cut.binary_search(&(i, at)).is_err() {
                        return shown;
                    }
                    hide_starts(shown.as_deref().unwrap_or(text), &starts).or(shown)
                })
            });
            let text = lines.collect();
            (hide_address(&self.url, &values), text)
        };
        PageSnapshot {
            url: self.url,
            text,
            revision: self.revision,
            held: Some(HeldByApp {
                token: passwords::token(&values),
                url: shown_url,
            }),
        }
    }
}

/// What `describe.js` read of an element, for the journal, without each text
/// that has one of `passwords`: next to a mark can be the rest of a secret that
/// only the service knows. The script cuts texts off, at most one unit before
/// 64: one that ends in the start of a password does not show either.
pub(super) fn hide_described(described: Described, passwords: &[String]) -> Described {
    let mut hidden = Hidden::default();
    for password in passwords {
        hidden.add(password, MIN_COPIED);
        hidden.add(&collapsed(password), MIN_COPIED);
    }
    if hidden.is_empty() {
        return described;
    }
    let starts = starts(passwords);
    let hide = |text: Option<String>| {
        text.map(|text| {
            let cut = text.encode_utf16().count() >= 63;
            let hides =
                hidden.redact(&text).is_some() || (cut && hide_starts(&text, &starts).is_some());
            if hides { MARK.to_owned() } else { text }
        })
    };
    Described {
        label: hide(described.label),
        text: hide(described.text),
        test_id: hide(described.test_id),
    }
}

/// `line` of a snapshot with each JSON string in it as `show` answers it for
/// its place and text, or as it is.
fn in_quotes(line: &str, show: impl Fn(usize, &str) -> Option<String>) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    let mut at = 0;
    while let Some(start) = rest.find('"') {
        let mut escaped = false;
        let end = rest[start + 1..].find(|c| {
            let ends = c == '"' && !escaped;
            escaped = c == '\\' && !escaped;
            ends
        });
        let Some(end) = end.map(|at| start + at + 2) else {
            break;
        };
        out.push_str(&rest[..start]);
        let quoted = &rest[start..end];
        match from_page_json::<String>(quoted).map(|text| show(at, &text)) {
            Ok(None) => out.push_str(quoted),
            Ok(Some(shown)) => out.push_str(&serde_json::Value::from(shown).to_string()),
            Err(_) => out.push_str(&format!("\"{MARK}\"")),
        }
        rest = &rest[end..];
        at += 1;
    }
    out.push_str(rest);
    out
}

/// `value` with white space as the page's scripts write it: what `\s` matches
/// in JavaScript.
pub(super) fn collapsed(value: &str) -> String {
    let space = |c: char| (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}';
    let words = value.split(space).filter(|word| !word.is_empty());
    words.collect::<Vec<_>>().join(" ")
}

/// What [`hide_starts`] looks for of each of `passwords`: a field's value keeps
/// its white space.
fn starts(passwords: &[String]) -> Vec<String> {
    let start = |password: &String| {
        let end = password.char_indices().nth(MAX_START);
        let start = end.map_or(&**password, |(end, _)| &password[..end]);
        [start.to_owned(), collapsed(start)]
    };
    let mut starts: Vec<_> = passwords.iter().flat_map(start).collect();
    starts.sort_unstable();
    starts.dedup();
    starts
}

/// `text`, which was cut off or is put together from texts that were, without
/// the start of one of `starts` where one of them can end. `None` when it has
/// none.
fn hide_starts(text: &str, starts: &[String]) -> Option<String> {
    let mut hidden = Vec::new();
    for password in starts {
        let Some((last, char)) = password.char_indices().nth(MIN - 1) else {
            continue;
        };
        for at in occurrences(text, &password[..last + char.len_utf8()]) {
            let pairs = text[at..].chars().zip(password.chars());
            let same = pairs.take_while(|(t, p)| t == p);
            let end = at + same.map(|(t, _)| t.len_utf8()).sum::<usize>();
            // `\u{FFFD}`: cut inside a character.
            let ends = |c: char| c.is_whitespace() || c == '\u{FFFD}';
            if text[end..].chars().next().is_none_or(ends) {
                hidden.push(at..end);
            }
        }
    }
    (!hidden.is_empty()).then(|| marked(text, hidden))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn projected(text: &str, cut: &[(usize, usize)], fields: &[&str]) -> Projected {
        Projected {
            url: "https://hunter22.a.test/Hunter22/Hunter?q=Hunter22".into(),
            text: text.into(),
            revision: 1,
            cut: cut.to_vec(),
            fields: fields.iter().map(|f| (*f).to_owned()).collect(),
        }
    }

    #[test]
    fn a_snapshot_shows_no_password_in_names_values_and_its_address() {
        let page = "- document \"Hi\"\n  - button \"Copy \\\"Hunter22\\\"\" [ref=e1]: \"ab\"\n  \
                    - text \"Hunter\"\n  - text \"ab c\"\n";
        let shown = projected(page, &[], &[]).without(vec!["Hunter22".into(), "ab".into()]);
        assert_eq!(
            shown.text,
            "- document \"Hi\"\n  - button \"Copy \\\"[secret]\\\"\" [ref=e1]: \"[secret]\"\n  \
             - text \"Hunter\"\n  - text \"ab c\"\n"
        );
        assert_eq!(
            shown.shown_url(),
            "https://[secret].a.test/[secret]/Hunter?q=[secret]"
        );
        // One that a field holds now is hidden in any text.
        let shown = projected(page, &[], &["ab"]).without(vec![]);
        assert!(shown.text.contains("\"[secret] c\""), "{}", shown.text);
        let shown = projected(page, &[], &[]).without(vec![]);
        assert_eq!(shown.text, page);
    }

    #[test]
    fn a_text_cut_off_inside_a_password_does_not_show_its_start() {
        let page = "- text \"Your Hunte\"\n- text \"Your Hunte\"\n- link \"Hunt Hunter22 at Hun\"\n\
                    - textbox \"Hunter\": \"a Hunter\"\n";
        let shown =
            projected(page, &[(1, 0), (2, 0), (3, 1)], &[]).without(vec!["Hunter22".into()]);
        assert_eq!(
            shown.text,
            "- text \"Your Hunte\"\n- text \"Your [secret]\"\n- link \"[secret] [secret] at Hun\"\n\
             - textbox \"Hunter\": \"a [secret]\"\n"
        );
    }

    #[test]
    fn a_password_is_hidden_with_its_white_space_collapsed() {
        for space in [" \u{a0}", "\u{feff}"] {
            let password = format!("Aqua{space}River");
            let page = format!(
                "- text \"At Aqua River\"\n- textbox: \"{password}\"\n- textbox: \"x Aqua{space}Ri\"\n"
            );
            let shown = projected(&page, &[(2, 0)], &[]).without(vec![password]);
            let hidden =
                "- text \"At [secret]\"\n- textbox: \"[secret]\"\n- textbox: \"x [secret]\"\n";
            assert_eq!(shown.text, hidden);
        }
    }

    /// A page chooses how many fields it fills in, and with how much.
    #[test]
    fn huge_passwords_do_not_hold_a_snapshot_up() {
        let passwords: Vec<_> = (0..48)
            .map(|n| format!("{n:04}{}", "p ".repeat(32 << 10)))
            .collect();
        let page = "- text \"0001p p\"\n".repeat(4000);
        let cut: Vec<_> = (0..4000).map(|line| (line, 0)).collect();
        let started = std::time::Instant::now();
        let shown = projected(&page, &cut, &[]).without(passwords);
        assert!(!shown.text.contains("0001p"));
        // A debug build takes about a second. Work for each value and line would
        // take minutes.
        let took = started.elapsed();
        assert!(took < std::time::Duration::from_secs(20), "{took:?}");
    }

    #[test]
    fn what_a_snapshot_hides_has_a_token_that_changes_with_it() {
        let token = |passwords: &[&str], fields: &[&str]| {
            let passwords = passwords.iter().map(|p| (*p).to_owned()).collect();
            let shown = projected("", &[], fields).without(passwords);
            shown.held.unwrap().token
        };
        assert_eq!(token(&["b", "a"], &[]), token(&["a"], &["b", "a"]));
        assert_ne!(token(&["a"], &[]), token(&["a", "b"], &[]));
        assert_ne!(token(&[], &[]), token(&["a"], &[]));
    }

    #[test]
    fn a_description_hides_a_password_and_one_cut_off_whole() {
        let long = format!("{} Hunter", "x".repeat(57));
        let described = Described {
            label: Some("Copy Hunter22".into()),
            text: Some(long),
            test_id: Some("Hunter".into()),
        };
        let shown = hide_described(described, &["Hunter22".into()]);
        assert_eq!(shown.label.as_deref(), Some("[secret]"));
        assert_eq!(shown.text.as_deref(), Some("[secret]"));
        assert_eq!(shown.test_id.as_deref(), Some("Hunter"));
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
}
