//! What the tab's password fields held, hidden in what the tab recorded and
//! in what its page shows. On Chromium the service hides them. Here a person
//! types them, so they stay in this process, as their sign-ins do
//! ([`crate::sign_in`]).

use std::cell::RefCell;
use std::ops::Range;

use clast_browser_engine::hidden::{Hidden, MIN_COPIED};
use clast_browser_engine::passwords::{self, BINDING, Passwords, WATCH, WORLD};
use clast_browser_engine::{
    AppWant, Described, HeldByApp, Inspected, InspectedChild, InspectedNode, PageSnapshot,
    ShownText, from_page_json, unescaped_selector,
};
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
/// What a browser replaces in the name of a download.
const UNNAMED: [char; 9] = ['"', '*', '/', ':', '<', '>', '?', '\\', '|'];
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
    // `: ` as in an error that says next why the address before it failed.
    let why = text.get(n).is_some_and(|(c, _)| *c == ':') && ends(text.get(n + 1));
    let ended = why || ends(text.get(n));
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
            // Another can start inside it, and end later.
            at += 1;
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
            let lines = self.text.split_inclusive('\n').enumerate();
            let lines = lines.map(|(i, line)| {
                in_quotes(line, |at, text| match self.cut.binary_search(&(i, at)) {
                    Ok(_) => hidden.redact_cut(text),
                    Err(_) => hidden.redact(text),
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
pub(super) fn collapsed(value: &str) -> String {
    let space = |c: char| (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}';
    let words = value.split(space).filter(|word| !word.is_empty());
    words.collect::<Vec<_>>().join(" ")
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
        let target = clast_browser_engine::InspectTarget::Selector("button".into());
        let found = clast_browser_engine::parse_inspected(element, &target);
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
