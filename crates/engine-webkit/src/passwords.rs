//! What the tab's password fields held, hidden in what the tab recorded and
//! in what its page shows. On Chromium the service hides them. Here a person
//! types them, so they stay in this process, as their sign-ins do
//! ([`crate::sign_in`]).

use std::cell::RefCell;

use clast_browser_engine::hidden::{Hidden, MIN_COPIED};
use clast_browser_engine::passwords::{self, BINDING, Passwords, WATCH, WORLD};
use clast_browser_engine::shown::{MARK, collapsed, hide_address};
use clast_browser_engine::{HeldByApp, PageSnapshot, from_page_json};
use objc2::rc::Retained;
use objc2::runtime::{NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{DefinedClass, MainThreadOnly, define_class, msg_send};
use objc2_foundation::NSString;
use objc2_web_kit::{
    WKContentWorld, WKScriptMessage, WKScriptMessageHandler, WKUserContentController, WKUserScript,
    WKUserScriptInjectionTime, WKWebViewConfiguration,
};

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
}
