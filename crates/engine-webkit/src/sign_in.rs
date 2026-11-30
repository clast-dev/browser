//! A person's sign-in on a page (#102), for the app to offer saving the
//! login. A script in a content world of its own reports the submitted
//! password and the username before it; the report stays in this process,
//! on [`WebKitContext::sign_ins`](crate::WebKitContext::sign_ins), and never
//! reaches the service or its agents.

use std::fmt;

use clast_browser_engine::TabId;
use objc2::rc::Retained;
use objc2::runtime::{NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{DefinedClass, MainThreadOnly, define_class, msg_send};
use objc2_foundation::NSString;
use objc2_web_kit::{
    WKContentWorld, WKScriptMessage, WKScriptMessageHandler, WKUserContentController, WKUserScript,
    WKUserScriptInjectionTime, WKWebViewConfiguration,
};
use serde::Deserialize;
use tokio::sync::broadcast;

const BINDING: &str = "clastSignIn";
const BRIDGE: &str = include_str!("sign_in_bridge.js");

/// A password a person submitted. Its `Debug` output hides it.
#[derive(Clone, PartialEq, Eq)]
pub struct Password(pub String);

impl fmt::Debug for Password {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Password(..)")
    }
}

/// A sign-in the person submitted in a tab's top frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignIn {
    /// The frame's origin, such as `https://example.com:443`.
    pub origin: String,
    /// Empty when the form had no username before the password.
    pub username: String,
    pub password: Password,
    /// The page's address when the person submitted. A failed sign-in
    /// usually leaves the tab there; a successful one moves on.
    pub page: String,
}

#[derive(Deserialize)]
struct Report {
    username: String,
    password: String,
    page: String,
}

pub(super) struct SignInState {
    tab: TabId,
    sign_ins: broadcast::WeakSender<(TabId, SignIn)>,
}

define_class!(
    // SAFETY: NSObject permits subclassing and WebKit delivers script
    // messages to this view's handler on the AppKit main thread.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = SignInState]
    pub(super) struct SignInHandler;

    unsafe impl NSObjectProtocol for SignInHandler {}

    unsafe impl WKScriptMessageHandler for SignInHandler {
        #[unsafe(method(userContentController:didReceiveScriptMessage:))]
        fn receive(&self, _: &WKUserContentController, message: &WKScriptMessage) {
            // SAFETY: the message, its frame and the frame's origin belong to
            // WebKit and are read during this main-thread callback.
            let (frame, body) = unsafe { (message.frameInfo(), message.body()) };
            // SAFETY: as above.
            if !unsafe { frame.isMainFrame() } {
                return;
            }
            let Some(body) = body.downcast_ref::<NSString>() else {
                return;
            };
            let Ok(report) = serde_json::from_str::<Report>(&body.to_string()) else {
                return;
            };
            // SAFETY: as above.
            let origin = unsafe {
                let origin = frame.securityOrigin();
                origin_text(
                    &origin.protocol().to_string(),
                    &origin.host().to_string(),
                    origin.port(),
                )
            };
            let sign_in = SignIn {
                origin,
                username: report.username,
                password: Password(report.password),
                page: report.page,
            };
            if let Some(sign_ins) = self.ivars().sign_ins.upgrade() {
                let _ = sign_ins.send((self.ivars().tab.clone(), sign_in));
            }
        }
    }
);

impl SignInHandler {
    /// Report sign-ins in the view built from `config` to `sign_ins`.
    pub(super) fn install(
        config: &WKWebViewConfiguration,
        tab: TabId,
        sign_ins: broadcast::WeakSender<(TabId, SignIn)>,
    ) {
        let mtm = config.mtm();
        let this = Self::alloc(mtm).set_ivars(SignInState { tab, sign_ins });
        // SAFETY: the configuration is being built on the AppKit thread. The
        // script and its handler live in a world of their own, in the main
        // frame only; the controller retains the handler.
        unsafe {
            let handler: Retained<Self> = msg_send![super(this), init];
            let world = WKContentWorld::worldWithName(&NSString::from_str(BINDING), mtm);
            let controller = config.userContentController();
            let script = WKUserScript::initWithSource_injectionTime_forMainFrameOnly_inContentWorld(
                WKUserScript::alloc(mtm),
                &NSString::from_str(BRIDGE),
                WKUserScriptInjectionTime::AtDocumentStart,
                true,
                &world,
            );
            controller.addUserScript(&script);
            controller.addScriptMessageHandler_contentWorld_name(
                ProtocolObject::from_ref(&*handler),
                &world,
                &NSString::from_str(BINDING),
            );
        }
    }
}

/// `protocol://host:port`; WebKit gives port 0 for the scheme's default.
fn origin_text(protocol: &str, host: &str, port: isize) -> String {
    if port == 0 {
        format!("{protocol}://{host}")
    } else {
        format!("{protocol}://{host}:{port}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_default_port_is_left_out() {
        assert_eq!(
            origin_text("https", "example.com", 0),
            "https://example.com"
        );
        assert_eq!(
            origin_text("http", "localhost", 5173),
            "http://localhost:5173"
        );
    }

    #[test]
    fn debug_output_hides_the_password() {
        let sign_in = SignIn {
            origin: "https://example.com".into(),
            username: "ada".into(),
            password: Password("hunter2".into()),
            page: "https://example.com/login".into(),
        };
        assert!(!format!("{sign_in:?}").contains("hunter2"));
    }
}
