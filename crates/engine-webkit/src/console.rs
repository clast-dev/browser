//! A tab's console messages, uncaught exceptions and unhandled rejections.
//!
//! WebKit hands an app no console messages: its private
//! `_webView:didReceiveConsoleLogForTesting:` passes only a call's first
//! argument, without a level. So a script wraps the page's `console` before
//! the page's own scripts run, and a second one, in a content world the page
//! cannot reach, listens for errors and reports both. The wrapper passes
//! every call on, and Web Inspector still shows the page's own line for it.

use std::cell::RefCell;
use std::collections::VecDeque;

use clast_browser_engine::{ConsoleMessage, Level, from_page_json};
use objc2::rc::Retained;
use objc2::runtime::{NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{DefinedClass, MainThreadOnly, define_class, msg_send};
use objc2_foundation::{NSString, NSUUID};
use objc2_web_kit::{
    WKContentWorld, WKScriptMessage, WKScriptMessageHandler, WKUserContentController, WKUserScript,
    WKUserScriptInjectionTime, WKWebViewConfiguration,
};
use serde::Deserialize;

use crate::dialog::bounded;

const BINDING: &str = "clastConsole";
const BRIDGE: &str = include_str!("console_bridge.js");

/// Messages kept per tab, as the Chromium engine keeps them.
pub const CONSOLE_KEPT: usize = 1000;

#[derive(Deserialize)]
#[serde(untagged)]
enum Report {
    /// The page handled the error reported under this id after all.
    Caught { caught: String },
    Message {
        level: Kind,
        text: String,
        url: Option<String>,
        /// Set for an error, which may still turn out caught.
        id: Option<String>,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Kind {
    Debug,
    Info,
    Warning,
    Error,
}

impl From<Kind> for Level {
    fn from(kind: Kind) -> Self {
        match kind {
            Kind::Debug => Level::Debug,
            Kind::Info => Level::Info,
            Kind::Warning => Level::Warning,
            Kind::Error => Level::Error,
        }
    }
}

/// The newest messages since the tab opened, whichever document logged them.
#[derive(Default)]
pub(super) struct Log(VecDeque<(Option<String>, ConsoleMessage)>);

impl Log {
    fn record(&mut self, body: &str) {
        let Ok(reports) = from_page_json::<Vec<Report>>(body) else {
            return;
        };
        for report in reports {
            match report {
                Report::Caught { caught } => {
                    self.0.retain(|(id, _)| id.as_ref() != Some(&caught));
                }
                Report::Message {
                    level,
                    text,
                    url,
                    id,
                } => {
                    if self.0.len() == CONSOLE_KEPT {
                        self.0.pop_front();
                    }
                    let message = ConsoleMessage {
                        level: level.into(),
                        text: bounded(&text),
                        url: url.filter(|url| !url.is_empty()).map(|url| bounded(&url)),
                    };
                    self.0.push_back((id, message));
                }
            }
        }
    }
}

define_class!(
    // SAFETY: NSObject permits subclassing and WebKit delivers script
    // messages to this view's handler on the AppKit main thread.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = RefCell<Log>]
    pub(super) struct ConsoleHandler;

    unsafe impl NSObjectProtocol for ConsoleHandler {}

    unsafe impl WKScriptMessageHandler for ConsoleHandler {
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

impl ConsoleHandler {
    /// Record the console of every frame in the view built from `config`.
    pub(super) fn install(config: &WKWebViewConfiguration) -> Retained<Self> {
        let mtm = config.mtm();
        let this = Self::alloc(mtm).set_ivars(RefCell::default());
        let bridge = BRIDGE.trim_end().trim_end_matches(';');
        let channel = NSUUID::new().UUIDString();
        // SAFETY: the configuration is being built on the AppKit thread. The
        // handler exists only in the bridge's own world; the controller
        // retains it.
        unsafe {
            let handler: Retained<Self> = msg_send![super(this), init];
            let world = WKContentWorld::worldWithName(&NSString::from_str(BINDING), mtm);
            let controller = config.userContentController();
            controller.addScriptMessageHandler_contentWorld_name(
                ProtocolObject::from_ref(&*handler),
                &world,
                &NSString::from_str(BINDING),
            );
            for (in_page, world) in [(false, world), (true, WKContentWorld::pageWorld(mtm))] {
                let source = format!("({bridge})({in_page}, '{channel}');");
                let script =
                    WKUserScript::initWithSource_injectionTime_forMainFrameOnly_inContentWorld(
                        WKUserScript::alloc(mtm),
                        &NSString::from_str(&source),
                        WKUserScriptInjectionTime::AtDocumentStart,
                        false,
                        &world,
                    );
                controller.addUserScript(&script);
            }
            handler
        }
    }

    pub(super) fn messages(&self) -> Vec<ConsoleMessage> {
        self.ivars()
            .borrow()
            .0
            .iter()
            .map(|e| e.1.clone())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(log: &Log) -> Vec<&str> {
        log.0.iter().map(|(_, m)| m.text.as_str()).collect()
    }

    #[test]
    fn a_caught_error_goes_and_the_rest_stays_in_order() {
        let mut log = Log::default();
        log.record(r#"[{"level":"warning","text":"first","url":""}]"#);
        log.record(r#"[{"level":"error","text":"thrown","url":"http://a/x.js","id":"d 0"}]"#);
        log.record(
            r#"[{"level":"error","text":"kept","id":"d 1"},{"level":"debug","text":"last"}]"#,
        );
        assert_eq!(texts(&log), ["first", "thrown", "kept", "last"]);
        assert_eq!(log.0[0].1.level, Level::Warning);
        assert_eq!(log.0[0].1.url, None, "an empty url is no url");
        assert_eq!(log.0[1].1.url.as_deref(), Some("http://a/x.js"));
        log.record(r#"[{"caught":"d 0"}]"#);
        log.record("garbled");
        assert_eq!(texts(&log), ["first", "kept", "last"]);
    }

    #[test]
    fn the_newest_messages_stay_and_long_text_is_cut_with_a_mark() {
        let mut log = Log::default();
        for n in 0..CONSOLE_KEPT + 5 {
            log.record(&format!(r#"[{{"level":"info","text":"{n}"}}]"#));
        }
        assert_eq!(log.0.len(), CONSOLE_KEPT);
        assert_eq!(texts(&log)[0], "5");
        // What the script sends of a longer text: one character past the cut.
        let long = "x".repeat(8193);
        log.record(&format!(r#"[{{"level":"info","text":"{long}"}}]"#));
        assert_eq!(texts(&log)[CONSOLE_KEPT - 1], format!("{} …", &long[1..]));
    }
}
