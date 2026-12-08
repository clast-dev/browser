//! What the tab's password fields held, hidden in what the tab recorded. On
//! Chromium the service hides them in its traffic. Here a person types them,
//! so they stay in this process, as their sign-ins do ([`crate::sign_in`]).

use std::cell::RefCell;
use std::ops::Range;

use clast_browser_engine::passwords::{BINDING, Passwords, WATCH, WORLD};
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
/// it, or the start of it a page sent while it was being typed.
fn found(text: &[Written], starts: bool, password: &[char]) -> Option<usize> {
    let same = |(t, p): &(&Written, &char)| t.0 == **p || (t.0 == '+' && **p == ' ');
    let n = text.iter().zip(password).take_while(same).count();
    let whole = n == password.len();
    let ended = ends(text.get(n));
    let hidden = (n >= MIN && (whole || ended)) || (whole && n > 0 && starts && ended);
    hidden.then_some(n)
}

/// `text` without `passwords`, also where it has them percent- or
/// JSON-encoded, as in a URL.
pub(super) fn hide(text: &str, passwords: &[String]) -> String {
    let mut wanted: Vec<Vec<char>> = Vec::new();
    for password in passwords {
        let json = serde_json::Value::from(&**password).to_string();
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
                .filter_map(|password| found(&read[at..], starts, password))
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

#[cfg(test)]
mod tests {
    use super::*;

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
